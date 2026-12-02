// The interactive coding agent's process entry point.
//
// Argument parsing lives in `cli/args.rs`; everything after the parse - settings, a real session, the
// transport and the TUI loop - lives in `modes/interactive/tui_renderer.rs`. The binary is deliberately
// only the handle that turns a parse failure into an exit code.
//
// The assertion this binary makes is that interactive mode has a transport: `AgentOptions::default()`
// carries a `MissingStreamFn` whose every prompt fails, so the renderer builds a `StreamFn` over
// `dpi-ai`'s facade before it constructs the session. No provider or key means a clear error, never a
// fabricated assistant answer.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(dpi_coding_agent::modes::interactive::tui_renderer::main(
        args,
    ));
}
