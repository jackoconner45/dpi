// The documentation-eval CLI, `packages/evals/src/cli.ts`.
//
// `parseEvalCli` is fully ported. The CLI's pure identity/digest pieces (`containerPath`,
// `normalizeDiscoveredFile`, `compareDiscovery`, `artifactRunId`, protocol construction, SHA-256
// protocol digest) are ported, and `run_eval_cli` reproduces `main`'s flow against the ported
// `crate::docker` functions. It cannot work against a rust-dpi checkout as-is because the Docker
// images and `evals/**/*.docs.eval.ts` scripts are TypeScript/pi artifacts of `packages/evals`
// (see docs/GAPS.md); nothing here shells out except `docker` itself.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::docker::{self, BuiltImages};
use crate::plan::{self, DiscoveredEvalCase, EvalTask};
use crate::report::{
    self, EvalComparisonReport, EvalObservation, errored_observation,
    format_eval_comparison_report, read_task_observation, summarize_eval_observations,
};

/// `RUNNER_OPTIONS`.
const RUNNER_OPTIONS: [&str; 3] = ["--provider", "--model", "--runs-per-variant"];
/// `FILTER_OPTIONS`.
const FILTER_OPTIONS: [&str; 2] = ["-t", "--testNamePattern"];
/// `.docs.eval.ts`.
const DOCS_EVAL_SUFFIX: &str = ".docs.eval.ts";
/// Container package prefix, `/repo/packages/evals/`.
const CONTAINER_PACKAGE_PREFIX: &str = "/repo/packages/evals/";

/// `EvalCliOptions`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvalCliOptions {
    /// `--provider` or `DPI_PROVIDER`.
    pub provider: Option<String>,
    /// `--model` or `DPI_MODEL`.
    pub model: Option<String>,
    /// `--runs-per-variant` or `DPI_EVAL_RUNS_PER_VARIANT`, default 1.
    pub runs_per_variant: u32,
    /// `*.docs.eval.ts` files explicitly requested.
    pub requested_files: Vec<String>,
    /// Args forwarded to discovery (`-t`, `--testNamePattern`, `--testNamePattern=...`).
    pub discovery_args: Vec<String>,
}

/// Environment `parseEvalCli` reads when no CLI model selection is given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliEnvironment {
    /// `DPI_PROVIDER`.
    pub dpi_provider: Option<String>,
    /// `DPI_MODEL`.
    pub dpi_model: Option<String>,
    /// `DPI_EVAL_RUNS_PER_VARIANT`.
    pub dpi_eval_runs_per_variant: Option<String>,
}

/// Error from CLI parsing or orchestration, the original's `Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError(pub String);

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for CliError {}

/// `parseEvalCli`.
pub fn parse_eval_cli(
    args: &[String],
    environment: &CliEnvironment,
) -> Result<EvalCliOptions, CliError> {
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut runs_text: Option<String> = None;
    let mut cli_selected_model = false;
    let mut requested_files: Vec<String> = Vec::new();
    let mut discovery_args: Vec<String> = Vec::new();

    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        index += 1;
        if argument.ends_with(DOCS_EVAL_SUFFIX) {
            requested_files.push(argument.clone());
            continue;
        }
        if FILTER_OPTIONS.contains(&argument.as_str()) {
            let value = args
                .get(index)
                .ok_or_else(|| CliError(format!("Missing value for {argument}.")))?;
            discovery_args.push(argument.clone());
            discovery_args.push(value.clone());
            index += 1;
            continue;
        }
        if let Some(rest) = argument.strip_prefix("--testNamePattern=") {
            if rest.is_empty() {
                return Err(CliError("Missing value for --testNamePattern.".to_string()));
            }
            discovery_args.push(argument.clone());
            continue;
        }

        let (name, inline_value) = match argument.find('=') {
            Some(equals) => (
                &argument[..equals],
                Some(argument[equals + 1..].to_string()),
            ),
            None => (argument.as_str(), None),
        };
        if RUNNER_OPTIONS.contains(&name) {
            let has_inline_value = inline_value.is_some();
            let value = match inline_value {
                Some(value) => value,
                None => {
                    let next = args
                        .get(index)
                        .ok_or_else(|| CliError(format!("Missing value for {name}.")))?;
                    index += 1;
                    next.clone()
                }
            };
            // `if (!value || (equals === -1 && value.startsWith("-")))`.
            if value.is_empty() || (!has_inline_value && value.starts_with('-')) {
                return Err(CliError(format!("Missing value for {name}.")));
            }
            match name {
                "--provider" => provider = Some(value),
                "--model" => model = Some(value),
                _ => runs_text = Some(value),
            }
            if name != "--runs-per-variant" {
                cli_selected_model = true;
            }
            continue;
        }
        return Err(CliError(format!("Unsupported eval argument: {argument}")));
    }

    let provider = provider
        .map(|provider| provider.trim().to_string())
        .filter(|provider| !provider.is_empty());
    let model = model
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty());
    let (provider, model) = if cli_selected_model {
        match (provider, model) {
            (Some(provider), Some(model)) => (Some(provider), Some(model)),
            _ => {
                return Err(CliError(
                    "CLI model selection requires both --provider and --model.".to_string(),
                ));
            }
        }
    } else {
        let provider = environment
            .dpi_provider
            .as_deref()
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .map(str::to_string);
        let model = environment
            .dpi_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_string);
        if provider.is_some() != model.is_some() {
            return Err(CliError(
                "Set both DPI_PROVIDER and DPI_MODEL, or neither.".to_string(),
            ));
        }
        (provider, model)
    };

    let configured_runs = runs_text
        .or_else(|| environment.dpi_eval_runs_per_variant.clone())
        .map(|runs| runs.trim().to_string());
    let runs_per_variant = match configured_runs.as_deref().filter(|runs| !runs.is_empty()) {
        None => 1u32,
        Some(runs) => {
            // `Number(configuredRuns)`, `Number.isSafeInteger`, `>= 1`.
            let number = js_number(runs).ok_or_else(|| {
                CliError("Runs per variant must be a positive integer.".to_string())
            })?;
            if !((1.0..=u32::MAX as f64).contains(&number) && number.fract() == 0.0) {
                return Err(CliError(
                    "Runs per variant must be a positive integer.".to_string(),
                ));
            }
            number as u32
        }
    };

    Ok(EvalCliOptions {
        provider,
        model,
        runs_per_variant,
        requested_files,
        discovery_args,
    })
}

/// JS `Number(string)`; `None` for `NaN`. Shared with [`crate::harness`].
#[must_use]
pub fn js_number(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
}

/// `artifactRunId`: `${new Date().toISOString().replaceAll(":", "-")}_${randomUUID()}`.
#[must_use]
pub fn artifact_run_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    format!(
        "{}_{}",
        iso8601_utc_millis(millis).replace(':', "-"),
        uuid_v4()
    )
}

/// `new Date(ms).toISOString()`, `YYYY-MM-DDTHH:MM:SS.mmmZ`.
#[must_use]
pub fn iso8601_utc_millis(millis_since_epoch: i64) -> String {
    let seconds = millis_since_epoch.div_euclid(1000);
    let millis = millis_since_epoch.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// `randomUUID()`, v4.
fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = file.read_exact(&mut bytes);
    } else {
        // Fallback: time-seeded; not a security boundary in this CI tooling.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (nanos >> ((index % 16) * 8)) as u8 ^ (index as u8).wrapping_mul(97);
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// `containerPath`: `resolve(packageRoot, path)`, require inside `packageRoot`, `/`-separated.
pub fn container_path(package_root: &Path, path: &str) -> Result<String, CliError> {
    let absolute = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        package_root.join(path)
    };
    let absolute = normalize_lexically(&absolute);
    let package_root = normalize_lexically(package_root);
    let relative = absolute
        .strip_prefix(&package_root)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .map_err(|_| {
            CliError(format!(
                "Eval file must be inside {}: {path}",
                package_root.display()
            ))
        })?;
    // `packageRelative.startsWith("..")`; `resolve` output can't contain `..` after normalization.
    if relative.starts_with("..") {
        return Err(CliError(format!(
            "Eval file must be inside {}: {path}",
            package_root.display()
        )));
    }
    Ok(relative)
}

/// `node:path.resolve`, lexical only.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `normalizeDiscoveredFile`.
pub fn normalize_discovered_file(path: &str) -> Result<String, CliError> {
    path.strip_prefix(CONTAINER_PACKAGE_PREFIX)
        .map(str::to_string)
        .ok_or_else(|| {
            CliError(format!(
                "Discovered eval path is outside the container package: {path}"
            ))
        })
}

/// `compareDiscovery`: both variants must discover the same cases (`fullName` + normalized `file`).
pub fn compare_discovery(
    left: &[DiscoveredEvalCase],
    right: &[DiscoveredEvalCase],
) -> Result<(), CliError> {
    let identities = |cases: &[DiscoveredEvalCase]| -> Result<Vec<String>, CliError> {
        let mut identities: Vec<String> = cases
            .iter()
            .map(|case| {
                serde_json::to_string(&(
                    case.full_name.as_str(),
                    normalize_discovered_file(&case.file)?,
                ))
                .map_err(|error| CliError(error.to_string()))
            })
            .collect::<Result<_, _>>()?;
        identities.sort();
        Ok(identities)
    };
    if identities(left)? != identities(right)? {
        return Err(CliError(
            "Documentation variants discovered different eval cases.".to_string(),
        ));
    }
    Ok(())
}

/// `protocol`, the schema-versioned plan artifact.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalProtocol {
    /// `schemaVersion: 1`.
    pub schema_version: u32,
    /// `provider/model`.
    pub model: String,
    /// `runsPerVariant`.
    pub runs_per_variant: u32,
    /// Built images.
    pub images: BuiltImages,
    /// Selected files.
    pub files: Vec<String>,
    /// `{ evalSet, caseId, file }` per case.
    pub cases: Vec<ProtocolCase>,
    /// Scheduled tasks.
    pub tasks: Vec<EvalTask>,
}

/// One protocol case.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolCase {
    /// `<eval set>`.
    pub eval_set: String,
    /// `<case>`.
    pub case_id: String,
    /// File.
    pub file: String,
}

/// `createTaskPlan` output + protocol digest inputs.
pub struct PlannedProtocol {
    /// The protocol.
    pub protocol: EvalProtocol,
    /// Scheduled tasks.
    pub tasks: Vec<EvalTask>,
    /// `sha256(JSON.stringify(protocol))`.
    pub protocol_digest: String,
}

/// Build the protocol from discovered cases, `protocol` in `main`.
pub fn build_protocol(
    model_identity: &str,
    runs_per_variant: u32,
    images: BuiltImages,
    files: Vec<String>,
    cases: Vec<DiscoveredEvalCase>,
) -> Result<PlannedProtocol, CliError> {
    let tasks = plan::create_task_plan(&cases, model_identity, runs_per_variant)
        .map_err(|error| CliError(error.0))?;
    let protocol = EvalProtocol {
        schema_version: 1,
        model: model_identity.to_string(),
        runs_per_variant,
        images,
        files,
        cases: cases
            .iter()
            .map(|case| ProtocolCase {
                eval_set: case.eval_set.clone(),
                case_id: case.case_id.clone(),
                file: case.file.clone(),
            })
            .collect(),
        tasks: tasks.clone(),
    };
    let protocol_text =
        serde_json::to_string(&protocol).map_err(|error| CliError(error.to_string()))?;
    let protocol_digest = crate::sha::sha256_hex(protocol_text.as_bytes());
    Ok(PlannedProtocol {
        protocol,
        tasks,
        protocol_digest,
    })
}

/// `main`, `runEvalCli`: the CLI flow against `package_root`, artifacts under `<packageRoot>/.eval/<run>`.
pub async fn run_eval_cli(
    args: &[String],
    environment: &CliEnvironment,
    package_root: &Path,
    repository_root: &Path,
) -> Result<EvalComparisonReport, CliError> {
    let cli = parse_eval_cli(args, environment)?;
    let provider = cli.provider.clone().ok_or_else(|| {
        CliError("Set DPI_PROVIDER and DPI_MODEL, or pass --provider and --model.".to_string())
    })?;
    let model = cli.model.clone().ok_or_else(|| {
        CliError("Set DPI_PROVIDER and DPI_MODEL, or pass --provider and --model.".to_string())
    })?;
    let model_identity = format!("{provider}/{model}");

    let package_root = normalize_lexically(package_root);
    let mut files: Vec<String> = if cli.requested_files.is_empty() {
        // glob `evals/**/*.docs.eval.ts`
        glob_docs_eval(&package_root.join("evals"), &package_root)?
    } else {
        cli.requested_files
            .iter()
            .map(|file| container_path(&package_root, file))
            .collect::<Result<Vec<_>, _>>()?
    };
    files.sort();
    if files.is_empty() {
        return Err(CliError(
            "No documentation eval files were selected.".to_string(),
        ));
    }
    for file in &files {
        if !file.ends_with(DOCS_EVAL_SUFFIX) {
            return Err(CliError(format!(
                "Documentation runner cannot execute non-doc eval: {file}"
            )));
        }
    }

    let artifact_directory = package_root.join(".eval").join(artifact_run_id());
    std::fs::create_dir_all(&artifact_directory).map_err(|error| CliError(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            std::fs::set_permissions(&artifact_directory, std::fs::Permissions::from_mode(0o700));
    }
    let auth_path = {
        let mut environment_map = std::collections::BTreeMap::new();
        for (name, value) in std::env::vars() {
            environment_map.insert(name, value);
        }
        docker::require_eval_auth_file(&provider, &environment_map)
            .map_err(|error| CliError(error.0))?
    };

    let images =
        docker::build_images(&package_root, repository_root).map_err(|error| CliError(error.0))?;
    if images.without_docs.id == images.with_docs.id {
        return Err(CliError(
            "Documentation variants resolved to the same image.".to_string(),
        ));
    }
    let docker_context = docker::create_docker_context(
        images.clone(),
        artifact_directory.clone(),
        auth_path,
        provider,
        model,
        cli.runs_per_variant,
        package_root.clone(),
    );

    let mut discoveries: Vec<Vec<DiscoveredEvalCase>> = Vec::new();
    for variant in plan::DOCUMENTATION_VARIANTS {
        let path = docker::discover_cases(&docker_context, variant, &files, &cli.discovery_args)
            .map_err(|error| CliError(error.0))?;
        let text = std::fs::read_to_string(&path).map_err(|error| CliError(error.to_string()))?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|error| CliError(error.to_string()))?;
        discoveries.push(plan::parse_discovered_cases(&value).map_err(|error| CliError(error.0))?);
    }
    compare_discovery(&discoveries[0], &discoveries[1])?;
    let mut cases = discoveries[0].clone();
    for case in &mut cases {
        case.file = normalize_discovered_file(&case.file)?;
    }
    if cases.is_empty() {
        return Err(CliError(
            "No documentation eval cases matched the selection.".to_string(),
        ));
    }

    let PlannedProtocol {
        protocol,
        tasks,
        protocol_digest,
    } = build_protocol(&model_identity, cli.runs_per_variant, images, files, cases)?;
    write_json(
        &artifact_directory.join("protocol.json"),
        &serde_json::to_value(&protocol).map_err(|error| CliError(error.to_string()))?,
        Some((
            "protocolDigest",
            serde_json::Value::String(protocol_digest.clone()),
        )),
    )?;
    std::fs::write(
        artifact_directory.join("expected-runs.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&tasks).map_err(|error| CliError(error.to_string()))?
        ),
    )
    .map_err(|error| CliError(error.to_string()))?;

    let mut observations: Vec<EvalObservation> = Vec::new();
    for (index, task) in tasks.iter().enumerate() {
        println!(
            "\n[{}/{}] {} > {} | {} | {} | run {}",
            index + 1,
            tasks.len(),
            task.eval_set,
            task.case_id,
            task.variant.as_str(),
            task.model,
            task.run_number
        );
        let report_path =
            docker::run_task(&docker_context, task).map_err(|error| CliError(error.0))?;
        let observation = match report_path {
            Some(report_path) => read_task_observation(task, &report_path, &artifact_directory)
                .await
                .map_err(|error| CliError(error.to_string()))?,
            None => errored_observation(task),
        };
        observations.push(observation);
        let jsonl: Vec<String> = observations
            .iter()
            .map(|item| serde_json::to_string(item).map_err(|error| CliError(error.to_string())))
            .collect::<Result<_, _>>()?;
        std::fs::write(
            artifact_directory.join("observations.jsonl"),
            format!("{}\n", jsonl.join("\n")),
        )
        .map_err(|error| CliError(error.to_string()))?;
    }

    let expected: Vec<report::ExpectedEvalRun> = tasks
        .iter()
        .map(|task| report::ExpectedEvalRun {
            eval_set: task.eval_set.clone(),
            case_id: task.case_id.clone(),
            variant: task.variant,
            model: task.model.clone(),
            run_number: task.run_number,
        })
        .collect();
    let report = summarize_eval_observations(&protocol_digest, &expected, &observations);
    let report_text = format_eval_comparison_report(&report);
    write_json(
        &artifact_directory.join("report.json"),
        &serde_json::to_value(&report).map_err(|error| CliError(error.to_string()))?,
        None,
    )?;
    std::fs::write(
        artifact_directory.join("report.txt"),
        format!("{report_text}\n"),
    )
    .map_err(|error| CliError(error.to_string()))?;
    println!(
        "\n{report_text}\n\nArtifacts: {}",
        artifact_directory.display()
    );
    Ok(report)
}

fn write_json(
    path: &Path,
    value: &serde_json::Value,
    extra: Option<(&str, serde_json::Value)>,
) -> Result<(), CliError> {
    let mut value = value.clone();
    if let (Some((key, extra_value)), serde_json::Value::Object(object)) = (extra, &mut value) {
        object.insert(key.to_string(), extra_value);
    }
    let text = serde_json::to_string_pretty(&value).map_err(|error| CliError(error.to_string()))?;
    std::fs::write(path, format!("{text}\n")).map_err(|error| CliError(error.to_string()))
}

/// `globSync("evals/**/*.docs.eval.ts", { cwd })`, `/`-separated results relative to `package_root`.
fn glob_docs_eval(root: &Path, package_root: &Path) -> Result<Vec<String>, CliError> {
    let mut out = Vec::new();
    if root.is_dir() {
        collect_docs_eval(root, package_root, &mut out)?;
    }
    out.sort();
    Ok(out)
}

fn collect_docs_eval(
    directory: &Path,
    package_root: &Path,
    out: &mut Vec<String>,
) -> Result<(), CliError> {
    for entry in std::fs::read_dir(directory).map_err(|error| CliError(error.to_string()))? {
        let entry = entry.map_err(|error| CliError(error.to_string()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| CliError(error.to_string()))?;
        if file_type.is_dir() {
            collect_docs_eval(&path, package_root, out)?;
        } else if file_type.is_file()
            && entry
                .file_name()
                .to_string_lossy()
                .ends_with(DOCS_EVAL_SUFFIX)
            && let Ok(relative) = path.strip_prefix(package_root)
        {
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_runner_options_filters_and_files() {
        let options = parse_eval_cli(
            &args(&[
                "--provider",
                "anthropic",
                "--model=claude",
                "--runs-per-variant",
                "3",
                "-t",
                "Add model",
                "--testNamePattern=x*",
                "evals/models.docs.eval.ts",
            ]),
            &CliEnvironment::default(),
        )
        .unwrap();
        assert_eq!(options.provider.as_deref(), Some("anthropic"));
        assert_eq!(options.model.as_deref(), Some("claude"));
        assert_eq!(options.runs_per_variant, 3);
        assert_eq!(
            options.requested_files,
            vec!["evals/models.docs.eval.ts".to_string()]
        );
        assert_eq!(
            options.discovery_args,
            vec![
                "-t".to_string(),
                "Add model".to_string(),
                "--testNamePattern=x*".to_string()
            ]
        );
    }

    #[test]
    fn cli_model_selection_requires_both_provider_and_model() {
        assert!(
            parse_eval_cli(
                &args(&["--provider", "anthropic"]),
                &CliEnvironment::default()
            )
            .is_err()
        );
        assert!(parse_eval_cli(&args(&["--model", "claude"]), &CliEnvironment::default()).is_err());
    }

    #[test]
    fn falls_back_to_environment_when_cli_does_not_select_model() {
        let env = CliEnvironment {
            dpi_provider: Some(" openai ".to_string()),
            dpi_model: Some(" gpt ".to_string()),
            dpi_eval_runs_per_variant: Some("2".to_string()),
        };
        let options = parse_eval_cli(&args(&[]), &env).unwrap();
        assert_eq!(options.provider.as_deref(), Some("openai"));
        assert_eq!(options.model.as_deref(), Some("gpt"));
        assert_eq!(options.runs_per_variant, 2);
        // half-set environment
        let half = CliEnvironment {
            dpi_provider: Some("openai".to_string()),
            ..CliEnvironment::default()
        };
        assert!(parse_eval_cli(&args(&[]), &half).is_err());
    }

    #[test]
    fn runs_per_variant_must_be_positive_integer() {
        let env = CliEnvironment::default();
        assert!(parse_eval_cli(&args(&["--runs-per-variant", "0"]), &env).is_err());
        assert!(parse_eval_cli(&args(&["--runs-per-variant", "-1"]), &env).is_err());
        assert!(parse_eval_cli(&args(&["--runs-per-variant", "1.5"]), &env).is_err());
        assert!(parse_eval_cli(&args(&["--runs-per-variant", "abc"]), &env).is_err());
        assert_eq!(
            parse_eval_cli(&args(&["--runs-per-variant", "1"]), &env)
                .unwrap()
                .runs_per_variant,
            1
        );
    }

    #[test]
    fn rejects_unsupported_arguments_and_missing_values() {
        let env = CliEnvironment::default();
        assert!(parse_eval_cli(&args(&["--nope"]), &env).is_err());
        assert!(parse_eval_cli(&args(&["--provider"]), &env).is_err());
        assert!(parse_eval_cli(&args(&["--provider", "--model"]), &env).is_err());
        assert!(parse_eval_cli(&args(&["-t"]), &env).is_err());
        assert!(parse_eval_cli(&args(&["--testNamePattern="]), &env).is_err());
    }

    #[test]
    fn normalize_discovered_file_strips_container_prefix() {
        assert_eq!(
            normalize_discovered_file("/repo/packages/evals/evals/a.docs.eval.ts").unwrap(),
            "evals/a.docs.eval.ts"
        );
        assert!(normalize_discovered_file("/other/a.ts").is_err());
    }

    #[test]
    fn compare_discovery_checks_identity_sets() {
        let case = |name: &str, file: &str| DiscoveredEvalCase {
            file: file.to_string(),
            full_name: name.to_string(),
            eval_set: name.split(" > ").next().unwrap_or("").to_string(),
            case_id: name.split(" > ").nth(1).unwrap_or("").to_string(),
        };
        let left = vec![case("A > b", "/repo/packages/evals/evals/a.docs.eval.ts")];
        let right = vec![case("A > b", "/repo/packages/evals/evals/a.docs.eval.ts")];
        assert!(compare_discovery(&left, &right).is_ok());
        let other = vec![case("A > c", "/repo/packages/evals/evals/a.docs.eval.ts")];
        assert!(compare_discovery(&left, &other).is_err());
    }

    #[test]
    fn container_path_resolves_inside_package_root() {
        let root = Path::new("/repo/packages/evals");
        assert_eq!(
            container_path(root, "evals/a.docs.eval.ts").unwrap(),
            "evals/a.docs.eval.ts"
        );
        assert_eq!(
            container_path(root, "evals/../evals/a.docs.eval.ts").unwrap(),
            "evals/a.docs.eval.ts"
        );
        assert!(container_path(root, "../outside.ts").is_err());
        assert!(container_path(root, "/etc/passwd").is_err());
    }

    #[test]
    fn iso8601_utc_formats_millis() {
        // 2026-11-28T00:00:00.000Z == 1795900800000 ms
        assert_eq!(
            iso8601_utc_millis(1_795_900_800_000),
            "2026-11-28T21:20:00.000Z"
        );
        assert_eq!(iso8601_utc_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso8601_utc_millis(1_795_900_800_001),
            "2026-11-28T21:20:00.001Z"
        );
    }
}
