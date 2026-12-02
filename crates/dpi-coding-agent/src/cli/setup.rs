// The process-level setup a CLI entrypoint runs before anything else.
//
// The original is 13 lines and mostly process globals: it sets `process.title`, marks the process as
// the coding agent with two environment variables, silences `process.emitWarning`, and configures
// undici. The undici half has no Rust counterpart - there is no global dispatcher to install when the
// HTTP client is a value the caller passes in - so what is portable, and ported here, is the
// environment contract: which variables mark a dpi process, and what they contain.

/// The environment variable that marks a process as the coding agent.
pub const DPI_CODING_AGENT_ENV: &str = "DPI_CODING_AGENT";

/// The generic marker some tools read to detect a coding agent, whatever the agent.
pub const AI_AGENT_ENV: &str = "AI_AGENT";

/// The value [`AI_AGENT_ENV`] carries; the original's literal, not the app name.
pub const AI_AGENT_VALUE: &str = "dpi";

/// The variables `setupCli` sets, as the pairs a caller applies.
///
/// Returned rather than applied so the module stays free of process-global mutation: a library that
/// writes `std::env` on load surprises its embedder, and the original's own `setupCli` is an explicit
/// call for exactly that reason.
#[must_use]
pub fn cli_environment() -> [(&'static str, &'static str); 2] {
    [
        (DPI_CODING_AGENT_ENV, "true"),
        (AI_AGENT_ENV, AI_AGENT_VALUE),
    ]
}

// Nothing here applies the pairs, deliberately. The crate denies `unsafe`, and `std::env::set_var` is
// `unsafe` from edition 2024 because a concurrent `getenv` is undefined behaviour - so writing the
// process environment belongs to the entrypoint binary, which knows its threads do not exist yet.
// The original's `setupCli` does it inline because JavaScript has no such constraint.

#[cfg(test)]
mod tests {
    use super::*;

    /// The two markers, spelled as the original spells them.
    #[test]
    fn the_environment_is_the_originals() {
        assert_eq!(
            cli_environment(),
            [("DPI_CODING_AGENT", "true"), ("AI_AGENT", "dpi")]
        );
    }

    /// The generic marker carries `pi`, not the app name, which is what the original hardcodes.
    #[test]
    fn the_agent_marker_is_the_literal_not_the_app_name() {
        assert_eq!(AI_AGENT_VALUE, "dpi");
    }

    /// The pairs are what a caller applies, so they carry the values a mutating call would write.
    #[test]
    fn the_pairs_carry_the_values_setup_writes() {
        let environment = cli_environment();
        assert_eq!(environment[0].0, DPI_CODING_AGENT_ENV);
        assert_eq!(environment[0].1, "true");
        assert_eq!(environment[1].0, AI_AGENT_ENV);
        assert_eq!(environment[1].1, "dpi");
    }
}
