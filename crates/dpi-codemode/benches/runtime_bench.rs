//! The codemode runtime's cost: starting a VM, running script code, and the memory it takes.
//!
//! Three phases, each run in its own process by `.auto/measure.sh`:
//!
//! - `startup` — a sandbox with a realistic tool table runs a short script that calls one tool. This
//!   is the cost an agent pays per codemode call: a fresh isolated VM, the prelude's lockdown, the
//!   script's compilation, one tool round trip, and teardown. It is the number the cache and the
//!   thread pool are meant to move.
//! - `compute` — the same sandbox runs CPU-bound JavaScript (objects, arrays, `JSON`, regexes, a
//!   numeric loop). Nothing here is host overhead: it is the interpreter's throughput.
//! - `calls` — a script that awaits many tool calls in sequence, which is the bridge's round-trip
//!   cost (JSON both ways, a promise per call, a host task per call).
//!
//! Every phase also reports the process's peak resident set size, so a change that buys time with
//! memory shows up instead of hiding.
//!
//! Time is the process's own CPU time (`getrusage`), not wall clock. This host runs other builds,
//! and a wall-clock reading picks up whatever else is running; the work here (prelude lockdown,
//! interpreter, teardown) is CPU-bound on threads inside this process, so CPU time is the same
//! number on an idle host and a stable one on a busy one. Wall clock is still reported as a monitor.
//!
//! `harness = false` because the numbers have to be comparable across runs: each phase warms up,
//! repeats, and reports the minimum, and a scenario's own allocation pattern is what would move
//! another scenario's numbers if they shared a process.

use std::sync::Arc;
use std::time::Instant;

use dpi_codemode::{ExecuteOptions, Sandbox, tool};

/// Tools a codemode script in this repository can reach: dpi's built-ins, with descriptions of the
/// length a model actually reads. The table is part of every execution's cost (it is serialized for
/// the prelude on each run), so a toy table would hide that.
fn tools() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "read_file",
            "Read a file from the workspace. Returns the file's contents as text, with line numbers when offset or limit is given. Paths are relative to the workspace root.",
        ),
        (
            "write_file",
            "Write a file to the workspace, creating parent directories. Returns the path written and the byte count. Use edit_file for a targeted change to a large file.",
        ),
        (
            "edit_file",
            "Replace one exact occurrence of old_text with new_text in a file. Returns the edited path and how many bytes changed. Fails when the text is absent or ambiguous.",
        ),
        (
            "glob",
            "Find files by glob pattern such as \"crates/**/src/*.rs\". Returns the matching paths sorted by modification time, most recent first.",
        ),
        (
            "grep",
            "Search file contents with a regular expression. Returns matching lines with their file and line number, grouped by file, up to the result limit.",
        ),
        (
            "bash",
            "Run a shell command in the workspace and return its stdout, stderr and exit code. The command runs with the session's environment and a deadline.",
        ),
        (
            "git_status",
            "Show the working tree status: branch, staged changes, unstaged changes and untracked paths.",
        ),
        (
            "git_diff",
            "Show the diff of unstaged or staged changes, optionally limited to one path or revision.",
        ),
        (
            "git_commit",
            "Create a commit from the staged changes with the given message and return the new revision.",
        ),
        (
            "web_search",
            "Search the web and return titles, URLs and snippets. Use web_fetch to read a result in full.",
        ),
        (
            "web_fetch",
            "Fetch a URL and return its content as markdown. Long pages are truncated; pass a selector to keep one region.",
        ),
        (
            "todo_write",
            "Replace the session's todo list with the given items, each with a status and a short description.",
        ),
        (
            "task",
            "Delegate a bounded task to a subagent and return its final message and the paths it wrote.",
        ),
        (
            "notebook_edit",
            "Edit one cell of a Jupyter notebook by cell index, replacing its source.",
        ),
        (
            "list_dir",
            "List a directory's entries with their type and size, one per line.",
        ),
        (
            "stat",
            "Return a path's type, size, modification time and permissions.",
        ),
        (
            "mkdir",
            "Create a directory and any missing parents. Returns the path.",
        ),
        (
            "rm",
            "Remove a file or an empty directory. Returns the path removed.",
        ),
        (
            "mv",
            "Move or rename a path. Returns the source and destination.",
        ),
        (
            "cp",
            "Copy a file or directory tree. Returns the source and destination.",
        ),
        (
            "sqlite_query",
            "Run one read-only SQL query against the session's database and return its rows as JSON.",
        ),
        (
            "http_request",
            "Send an HTTP request with a method, URL, headers and body; return the status, headers and body.",
        ),
        (
            "sleep_ms",
            "Wait for the given number of milliseconds. Returns nothing.",
        ),
        (
            "echo_value",
            "Return the argument object unchanged. Useful for checking how a value crosses the sandbox.",
        ),
    ]
}

fn sandbox() -> Sandbox {
    let mut sandbox = Sandbox::new().with_memory_limit(64 * 1024 * 1024);
    for (name, description) in tools() {
        let name = name.to_string();
        // A deterministic, cheap handler: the benchmark is the runtime, not the tool.
        let handler = tool(
            name.clone(),
            move |args: Option<serde_json::Value>, _context| {
                let name = name.clone();
                async move {
                    Ok(Some(serde_json::json!({
                        "tool": name,
                        "ok": true,
                        "echo": args,
                    })))
                }
            },
        )
        .description(description);
        sandbox.register_tool(handler).expect("names are unique");
    }
    sandbox
}

fn store() -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut store = std::collections::BTreeMap::new();
    store.insert("plan".to_string(), serde_json::json!({"step": 2, "of": 6}));
    store.insert(
        "last_file".to_string(),
        serde_json::json!("crates/dpi-codemode/src/vm.rs"),
    );
    store.insert("ids".to_string(), serde_json::json!([1, 2, 3, 4, 5]));
    store
}

/// Peak resident set size of this process, in kibibytes.
fn peak_rss_kb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest
                .trim()
                .trim_end_matches(" kB")
                .trim()
                .parse()
                .unwrap_or(0);
        }
    }
    0
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    values[values.len() / 2]
}

fn minimum(values: &[f64]) -> f64 {
    values.iter().cloned().fold(f64::INFINITY, f64::min)
}

/// This process's user + system CPU time, in milliseconds.
fn cpu_ms() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` writes the struct it is handed; `RUSAGE_SELF` is a valid `who`.
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
        usage.assume_init()
    };
    let seconds = usage.ru_utime.tv_sec + usage.ru_stime.tv_sec;
    let micros = usage.ru_utime.tv_usec + usage.ru_stime.tv_usec;
    seconds as f64 * 1000.0 + micros as f64 / 1000.0
}

/// One repetition's cost, measured both ways.
struct Sample {
    cpu_ms: f64,
    wall_ms: f64,
}

/// Reports a phase: the scored value is the cheapest repetition's CPU time, which is the cleanest
/// estimate of the work the phase costs (noise only adds). The median and the wall clock stay
/// visible as monitors.
fn report(prefix: &str, samples: &[Sample]) {
    let cpu: Vec<f64> = samples.iter().map(|sample| sample.cpu_ms).collect();
    let wall: Vec<f64> = samples.iter().map(|sample| sample.wall_ms).collect();
    println!("METRIC {prefix}_ms={:.3}", minimum(&cpu));
    println!("METRIC {prefix}_median_ms={:.3}", median(cpu));
    println!("METRIC {prefix}_wall_ms={:.3}", minimum(&wall));
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let phase = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "startup".to_string());
    match phase.as_str() {
        "startup" => startup().await,
        "compute" => compute().await,
        "calls" => calls().await,
        other => {
            eprintln!("unknown phase {other:?} (startup, compute, calls)");
            std::process::exit(2);
        }
    }
}

/// A fresh VM per call, like an agent's codemode tool: one tool round trip and a small amount of
/// script work. The measured section is the repeated `execute`; building the sandbox is setup.
async fn startup() {
    const RUNS: usize = 30;
    // One awaited tool call and a little local work. `tools.x(...)` issues its call as soon as it
    // is evaluated, so an un-awaited call is still a round trip: the loop below keeps them out of
    // the startup measurement, which is what the `calls` phase is for.
    let script = r#"
const seen = [];
for (let i = 0; i < 20; i++) {
  seen.push({ i, label: "run-" + i });
}
const last = await tools.read_file({ path: "crates/dpi-codemode/src/vm.rs" });
text("read " + last.echo.path + " after " + seen.length);
return seen.length;
"#;
    let sandbox = sandbox();
    let store = store();
    // Warm up so the first execution's cold page faults are not the measurement.
    for _ in 0..3 {
        let result = sandbox
            .execute(
                "return 1",
                ExecuteOptions {
                    store: store.clone(),
                    ..Default::default()
                },
            )
            .await
            .expect("the sandbox starts");
        assert!(result.is_ok());
    }
    let mut samples = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let cpu_before = cpu_ms();
        let start = Instant::now();
        let result = sandbox
            .execute(
                script,
                ExecuteOptions {
                    store: store.clone(),
                    ..Default::default()
                },
            )
            .await
            .expect("the sandbox starts");
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = cpu_ms() - cpu_before;
        assert!(result.is_ok(), "{result:?}");
        samples.push(Sample { cpu_ms, wall_ms });
    }
    report("startup", &samples);
    println!("METRIC startup_rss_kb={}", peak_rss_kb());
}

/// CPU-bound JavaScript: the interpreter's throughput on the work a codemode script does - objects,
/// a sort with a JS comparator, a Map grouping, string building, a JSON round trip of a tool-shaped
/// table, and regex sweeps - with no host call in the loop.
///
/// It deliberately does *not* centre on a tight arithmetic loop any more: measured per phase, the
/// engine's C flags take a 2M-iteration `acc = (acc + i * 31) % 1000003` loop from 230 ms to 121 ms
/// but the data work by 2-4%, so a mix that was 40% that loop scored codegen and not the scripts
/// agents run. 200k iterations stay, to keep the numeric paths exercised.
async fn compute() {
    const RUNS: usize = 5;
    let script = r#"
const rows = [];
for (let i = 0; i < 20000; i++) {
  rows.push({ id: i, name: "item-" + i, score: (i * 7919) % 1000, tags: i % 3 === 0 ? ["a", "b"] : ["c"] });
}
rows.sort((a, b) => a.score - b.score || a.id - b.id);
// Summarise the rows the way a script does before showing them to a model: group, slice, join.
const buckets = new Map();
for (const row of rows) {
  const key = row.score % 10;
  if (!buckets.has(key)) buckets.set(key, []);
  buckets.get(key).push(row.name);
}
const lines = [];
for (const [key, names] of buckets) {
  lines.push(key + ": " + names.slice(0, 50).join(", ") + " (" + names.length + ")");
}
const summary = lines.join("\n");
// A tool result arrives as JSON text, so a script that keeps it round-trips it.
const json = JSON.stringify(rows);
const parsed = JSON.parse(json);
let hits = 0;
const pattern = /item-[0-9]*7[0-9]/g;
for (let i = 0; i < parsed.length; i++) {
  if (pattern.test(parsed[i].name)) hits++;
  pattern.lastIndex = 0;
}
// A little arithmetic, so the interpreter's numeric paths are exercised without dominating the mix.
let acc = 0;
for (let i = 0; i < 200000; i++) acc = (acc + i * 31) % 1000003;
return { buckets: buckets.size, chars: summary.length, hits, rowChars: json.length, acc };
"#;
    let sandbox = sandbox();
    let store = store();
    for _ in 0..2 {
        let result = sandbox
            .execute(
                script,
                ExecuteOptions {
                    store: store.clone(),
                    ..Default::default()
                },
            )
            .await
            .expect("the sandbox starts");
        assert!(result.is_ok(), "{result:?}");
    }
    let mut samples = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let cpu_before = cpu_ms();
        let start = Instant::now();
        let result = sandbox
            .execute(
                script,
                ExecuteOptions {
                    store: store.clone(),
                    ..Default::default()
                },
            )
            .await
            .expect("the sandbox starts");
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = cpu_ms() - cpu_before;
        assert!(result.is_ok(), "{result:?}");
        samples.push(Sample { cpu_ms, wall_ms });
    }
    report("compute", &samples);
    println!("METRIC compute_rss_kb={}", peak_rss_kb());
}

/// Tool round trips through the bridge, sequential and parallel.
async fn calls() {
    const RUNS: usize = 5;
    let sequential = r#"
let sum = 0;
for (let i = 0; i < 200; i++) {
  const value = await tools.echo_value({ i });
  sum += value.echo.i;
}
return sum;
"#;
    let parallel = r#"
const results = await Promise.all(Array.from({ length: 200 }, (_, i) => tools.echo_value({ i })));
return results.reduce((sum, value) => sum + value.echo.i, 0);
"#;
    let sandbox = sandbox();
    let store = store();
    let mut sequential_samples = Vec::with_capacity(RUNS);
    let mut parallel_samples = Vec::with_capacity(RUNS);
    for _ in 0..2 {
        let result = sandbox
            .execute(
                sequential,
                ExecuteOptions {
                    store: store.clone(),
                    ..Default::default()
                },
            )
            .await
            .expect("the sandbox starts");
        assert!(result.is_ok(), "{result:?}");
    }
    for _ in 0..RUNS {
        for (script, samples) in [
            (sequential, &mut sequential_samples),
            (parallel, &mut parallel_samples),
        ] {
            let cpu_before = cpu_ms();
            let start = Instant::now();
            let result = sandbox
                .execute(
                    script,
                    ExecuteOptions {
                        store: store.clone(),
                        ..Default::default()
                    },
                )
                .await
                .expect("the sandbox starts");
            let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
            let cpu_ms = cpu_ms() - cpu_before;
            assert!(result.is_ok(), "{result:?}");
            samples.push(Sample { cpu_ms, wall_ms });
        }
    }
    report("calls", &sequential_samples);
    report("calls_parallel", &parallel_samples);
    println!("METRIC calls_rss_kb={}", peak_rss_kb());
}

// Keep `Arc` in scope for tools that need shared state in a future revision of the workload.
#[allow(dead_code)]
fn shared<T>(value: T) -> Arc<T> {
    Arc::new(value)
}
