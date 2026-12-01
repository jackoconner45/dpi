// The `pi` binary: the production entry point.
//
// Kept to a handle that turns the argument vector into an exit code, as the original's `cli.ts` is.
// The one thing it does beyond calling [`pi_coding_agent::cli::entry::main`] is apply the environment
// the crate cannot set itself: `std::env::set_var` is `unsafe` from edition 2024 (a concurrent
// `getenv` is undefined behaviour), and this is the moment before any other thread exists.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    for (name, value) in pi_coding_agent::cli::entry::startup_environment(&args) {
        // SAFETY: `main` has started no thread and spawned no child, so nothing can be reading the
        // process environment concurrently.
        unsafe {
            std::env::set_var(name, value);
        }
    }
    std::process::exit(pi_coding_agent::cli::entry::main(args));
}
