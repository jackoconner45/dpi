// What the JavaScript extension engine costs: startup, memory, and per-event latency.
//
// The question this answers is the one that decides whether the dynamic path is viable: what does a
// user pay for QuickJS that a compiled build does not? Three numbers.
//
//   1. **Peak memory.** Measured as the process's high-water RSS, which `VmHWM` reports in kB. Taken
//      before any VM exists and again after every example extension has loaded, so the difference is
//      what the engine and its VMs cost. A compiled build's delta is zero by construction.
//   2. **Load time.** One extension, from `JsExtension::load` to a factory that has registered its
//      handlers - the cost of a runtime, a context, the prelude, and the module.
//   3. **Per-event latency.** A `tool_call` dispatched through a scripting extension versus the same
//      decision taken by a compiled extension implementing the trait directly. The difference is the
//      price of the boundary: a JSON serialization, a channel round trip, a JS handler call, and a
//      reply parse.
//
// The comparison is deliberately unfavourable to JavaScript: the compiled extension here does the
// same work (a regex over the command) with no marshalling, so whatever gap appears is the boundary
// and nothing else.
//
// Run: cargo bench -p dpi-coding-agent --bench extensions
//
// `cargo bench` uses the `bench` profile, which is `release`, so these are the numbers a user sees.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dpi_coding_agent::extensions::js::api::HostBridge;
use dpi_coding_agent::extensions::js::engine::JsExtension;
use dpi_coding_agent::extensions::js::registry::{ScriptedExtension, ScriptedExtensions};
use dpi_coding_agent::extensions::{
    Extension, ExtensionError, ExtensionEvent, ExtensionHost, ExtensionMode, ExtensionReply,
    ToolCallVeto,
};

/// A host with the members the examples read.
struct BenchHost {
    cwd: String,
}

impl ExtensionHost for BenchHost {
    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Print
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn is_idle(&self) -> bool {
        true
    }

    fn is_project_trusted(&self) -> bool {
        false
    }
}

/// The same decision the JavaScript guard takes, taken in Rust with no boundary.
///
/// Written to do the equivalent work - two regex tests over the command - so the comparison measures
/// marshalling rather than a difference in what is computed.
struct CompiledGuard {
    denied: [regex_lite::Regex; 2],
}

impl CompiledGuard {
    fn new() -> Self {
        Self {
            denied: [
                regex_lite::Regex::new(r"rm\s+-rf\s+/(\s|$)").expect("a valid pattern"),
                regex_lite::Regex::new(r":\(\)\s*\{.*\};\s*:").expect("a valid pattern"),
            ],
        }
    }
}

#[async_trait]
impl Extension for CompiledGuard {
    fn name(&self) -> &str {
        "compiled-guard"
    }

    async fn on_event(
        &mut self,
        event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
    ) -> Result<ExtensionReply, ExtensionError> {
        let ExtensionEvent::ToolCall {
            tool_name, input, ..
        } = event
        else {
            return Ok(ExtensionReply::None);
        };
        if tool_name != "bash" {
            return Ok(ExtensionReply::None);
        }
        let command = input
            .get("command")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if self.denied.iter().any(|pattern| pattern.is_match(command)) {
            return Ok(ExtensionReply::Block(ToolCallVeto {
                reason: Some("refusing a destructive command".to_owned()),
                end_turn: true,
            }));
        }
        Ok(ExtensionReply::None)
    }
}

/// The process's peak resident set size in kilobytes, from `/proc/self/status`.
///
/// `VmHWM` is the kernel's own high-water mark, so it needs no sampling loop and cannot miss a spike
/// between reads - which a sampling approach would.
fn peak_rss_kb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let number = rest.trim().trim_end_matches(" kB").trim();
            return number.parse().unwrap_or(0);
        }
    }
    0
}

fn example(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/extensions")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} is readable: {error}", path.display()))
}

fn tool_call(command: &str) -> ExtensionEvent {
    ExtensionEvent::ToolCall {
        tool_name: "bash".to_owned(),
        input: serde_json::json!({ "command": command }).into(),
        tool_call_id: "bench-call".to_owned(),
    }
}

fn report(label: &str, value: impl std::fmt::Display, unit: &str) {
    println!("  {label:<46} {value} {unit}");
}

fn main() {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime starts");

    println!("\n=== JavaScript extensions: what the dynamic path costs ===\n");

    // --- memory ---------------------------------------------------------------------------
    //
    // The baseline is taken before a runtime exists, so "no QuickJS loaded" is the honest comparison
    // for a user who chose the compiled build.
    let baseline_rss = peak_rss_kb();

    let host = Arc::new(HostBridge::new("/work", "print"));
    let mut extensions = ScriptedExtensions::new(Arc::clone(&host));
    for name in ["bash-guard.js", "transcript-logger.js", "async-approval.js"] {
        extensions
            .add_scripted(name.trim_end_matches(".js"), name, &example(name))
            .unwrap_or_else(|error| panic!("{name} loads: {error}"));
    }
    // Dispatch once so the VMs are actually warm: loading a factory does not run every lazily compiled
    // function, and the peak would otherwise understate what a session costs.
    runtime.block_on(async {
        let bench_host = BenchHost {
            cwd: "/work".to_owned(),
        };
        let _ = extensions
            .dispatch(&tool_call("echo hi"), &bench_host)
            .await;
    });
    let loaded_rss = peak_rss_kb();

    println!("Memory (peak RSS, VmHWM):");
    report("native harness, no QuickJS loaded", baseline_rss, "kB");
    report("with 3 extensions loaded and warmed", loaded_rss, "kB");
    report("delta", loaded_rss.saturating_sub(baseline_rss), "kB");
    report(
        "delta per extension",
        loaded_rss.saturating_sub(baseline_rss) / 3,
        "kB",
    );

    // --- load time -------------------------------------------------------------------------
    let guard_source = example("bash-guard.js");
    let mut load_total = Duration::ZERO;
    const LOADS: u32 = 20;
    for _ in 0..LOADS {
        let host = HostBridge::new("/work", "print");
        let started = Instant::now();
        let extension = JsExtension::load("bash-guard", "bash-guard.js", &guard_source, host)
            .expect("the guard loads");
        load_total += started.elapsed();
        drop(extension);
    }

    println!("\nLoad time (runtime + context + prelude + module + factory):");
    report(
        "per extension",
        format!(
            "{:.2}",
            load_total.as_secs_f64() * 1000.0 / f64::from(LOADS)
        ),
        "ms",
    );
    report(
        "for 3 extensions (as above)",
        format!(
            "{:.2}",
            load_total.as_secs_f64() * 1000.0 / f64::from(LOADS) * 3.0
        ),
        "ms",
    );

    // --- per-event latency ----------------------------------------------------------------
    //
    // Same decision, two implementations. The compiled one is the floor; the difference is the cost of
    // crossing into QuickJS and back.
    const EVENTS: u32 = 2000;

    let mut compiled = CompiledGuard::new();
    let bench_host = BenchHost {
        cwd: "/work".to_owned(),
    };
    let destructive = tool_call("rm -rf / --no-preserve-root");

    let started = Instant::now();
    runtime.block_on(async {
        for _ in 0..EVENTS {
            let reply = compiled
                .on_event(black_box(&destructive), &bench_host)
                .await
                .expect("the compiled guard answers");
            black_box(reply);
        }
    });
    let compiled_elapsed = started.elapsed();

    let host = HostBridge::new("/work", "print");
    let mut scripted = ScriptedExtension::new(
        JsExtension::load("bash-guard", "bash-guard.js", &guard_source, host)
            .expect("the guard loads"),
    );

    let started = Instant::now();
    runtime.block_on(async {
        for _ in 0..EVENTS {
            let reply = scripted
                .on_event(black_box(&destructive), &bench_host)
                .await
                .expect("the scripted guard answers");
            black_box(reply);
        }
    });
    let scripted_elapsed = started.elapsed();

    let per = |elapsed: Duration| elapsed.as_secs_f64() * 1e6 / f64::from(EVENTS);

    println!("\nPer-event latency (a `tool_call` that blocks):");
    report(
        "compiled extension (the floor)",
        format!("{:.2}", per(compiled_elapsed)),
        "us",
    );
    report(
        "JavaScript extension",
        format!("{:.2}", per(scripted_elapsed)),
        "us",
    );
    report(
        "boundary cost",
        format!("{:.2}", per(scripted_elapsed) - per(compiled_elapsed)),
        "us",
    );
    report(
        "ratio",
        format!(
            "{:.1}",
            per(scripted_elapsed) / per(compiled_elapsed).max(0.001)
        ),
        "x",
    );

    // --- what a full session's extension cost looks like ----------------------------------
    //
    // A session runs on the order of 100 tool calls and 500 message events. Stated as a total so the
    // per-event number is not mistaken for something a user waits on.
    let session_events = 600.0;
    println!("\nA full session (600 events through one extension):");
    report(
        "compiled",
        format!("{:.2}", per(compiled_elapsed) * session_events / 1000.0),
        "ms",
    );
    report(
        "JavaScript",
        format!("{:.2}", per(scripted_elapsed) * session_events / 1000.0),
        "ms",
    );
    println!();
}
