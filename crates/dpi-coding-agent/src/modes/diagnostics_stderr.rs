// Writing runtime diagnostics to stderr, for the CLI and the non-interactive modes.
//
// `modes/diagnostics-stderr.ts` is twelve lines: it colours each diagnostic with `chalk`, prefixes an
// error or a warning, and hands the line to `console.error`. Two things about it are decisions
// rather than plumbing, and both are kept:
//
//   * **The prefix is part of the text.** `Error: ` and `Warning: ` are how a reader tells a fatal
//     problem from a recoverable one in a log that has no structure; an info line has no prefix.
//   * **Colour is a capability, not a constant.** `chalk` decides once per process whether the stream
//     supports colour (`NO_COLOR`, `FORCE_COLOR`, whether it is a TTY), and when it does not, the
//     text is what it would have been with no styling at all. The port makes that decision a
//     parameter instead of a hidden read of the environment, so a caller that knows its stream picks
//     [`ColorSupport`] and a test asserts both renderings. The escape sequences are `chalk`'s
//     (red `31`, yellow `33`, dim `2`, each closed by its own reset), so a coloured line is the same
//     bytes the original wrote.
//
// ## The one deviation
//
// `AgentSessionRuntimeDiagnostic` is declared in `core/agent-session-services.ts`, which is excluded
// from this crate as Tui-reachable. Its two members are modelled here as [`RuntimeDiagnostic`],
// because that is the type this module consumes and the shape is the whole contract.

use std::io::{self, Write};

/// One diagnostic the runtime collected while starting up.
///
/// `AgentSessionRuntimeDiagnostic`: a severity and the text a caller renders. Nothing else is part of
/// it, which is why a logger can render it without knowing what produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDiagnostic {
    /// How serious it is.
    pub kind: RuntimeDiagnosticKind,
    /// The text a caller renders.
    pub message: String,
}

impl RuntimeDiagnostic {
    /// An error, which aborts startup unless the app decides otherwise.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeDiagnosticKind::Error,
            message: message.into(),
        }
    }

    /// A warning: degraded, but usable.
    #[must_use]
    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeDiagnosticKind::Warning,
            message: message.into(),
        }
    }

    /// An informational line, which is neither of the above.
    #[must_use]
    pub fn info(message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeDiagnosticKind::Info,
            message: message.into(),
        }
    }
}

/// The severity of a [`RuntimeDiagnostic`], which is the `type` member of the original's interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeDiagnosticKind {
    /// Neither a failure nor a degradation.
    Info,
    /// Degraded but usable.
    Warning,
    /// Not usable.
    Error,
}

impl RuntimeDiagnosticKind {
    /// The wire spelling, which is also the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Whether the stream a diagnostic goes to can carry colour.
///
/// The original asks `chalk`, which decides once per process from `NO_COLOR`, `FORCE_COLOR` and
/// whether the stream is a TTY. Those are environment and host state, so the caller decides and this
/// module only renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSupport {
    /// No colour: the line is the plain text, as `chalk` writes it at colour level 0.
    None,
    /// The sixteen basic ANSI colours, which is what `chalk.red`/`.yellow`/`.dim` emit at level 1
    /// and above.
    Ansi,
}

/// One diagnostic as the line `console.error` receives, with its prefix and its colour.
#[must_use]
pub fn format_diagnostic(diagnostic: &RuntimeDiagnostic, color: ColorSupport) -> String {
    let prefix = match diagnostic.kind {
        RuntimeDiagnosticKind::Error => "Error: ",
        RuntimeDiagnosticKind::Warning => "Warning: ",
        RuntimeDiagnosticKind::Info => "",
    };
    let text = format!("{prefix}{}", diagnostic.message);
    match (color, diagnostic.kind) {
        (ColorSupport::None, _) => text,
        // `chalk.dim` closes with `22` rather than the foreground reset, because it sets an
        // attribute rather than a colour.
        (ColorSupport::Ansi, RuntimeDiagnosticKind::Info) => format!("\u{1b}[2m{text}\u{1b}[22m"),
        (ColorSupport::Ansi, RuntimeDiagnosticKind::Warning) => {
            format!("\u{1b}[33m{text}\u{1b}[39m")
        }
        (ColorSupport::Ansi, RuntimeDiagnosticKind::Error) => {
            format!("\u{1b}[31m{text}\u{1b}[39m")
        }
    }
}

/// `writeDiagnosticsToStderr`: every diagnostic, one line each, to `writer`.
///
/// A write failure is returned rather than ignored: the original's `console.error` swallows it, but
/// a caller that cannot report a diagnostic should learn that it could not. The lines already
/// written stay written.
pub fn write_diagnostics_to_stderr<W: Write>(
    diagnostics: &[RuntimeDiagnostic],
    color: ColorSupport,
    mut writer: W,
) -> io::Result<()> {
    for diagnostic in diagnostics {
        writeln!(writer, "{}", format_diagnostic(diagnostic, color))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_severity_has_its_prefix_and_no_other_member() {
        assert_eq!(
            format_diagnostic(&RuntimeDiagnostic::error("boom"), ColorSupport::None),
            "Error: boom"
        );
        assert_eq!(
            format_diagnostic(&RuntimeDiagnostic::warning("hmm"), ColorSupport::None),
            "Warning: hmm"
        );
        assert_eq!(
            format_diagnostic(&RuntimeDiagnostic::info("fyi"), ColorSupport::None),
            "fyi"
        );
    }

    #[test]
    fn the_colour_sequences_are_chalks() {
        // The prefix is inside the colour, as `chalk(`${prefix}${message}`)` colours one string: the
        // escape opens before `Error: `, not after it.
        assert_eq!(
            format_diagnostic(&RuntimeDiagnostic::error("x"), ColorSupport::Ansi),
            "\u{1b}[31mError: x\u{1b}[39m"
        );
        assert_eq!(
            format_diagnostic(&RuntimeDiagnostic::warning("x"), ColorSupport::Ansi),
            "\u{1b}[33mWarning: x\u{1b}[39m"
        );
        assert_eq!(
            format_diagnostic(&RuntimeDiagnostic::info("x"), ColorSupport::Ansi),
            "\u{1b}[2mx\u{1b}[22m"
        );
    }

    #[test]
    fn a_batch_writes_one_line_each_in_order() {
        let diagnostics = [
            RuntimeDiagnostic::error("one"),
            RuntimeDiagnostic::info("two"),
            RuntimeDiagnostic::warning("three"),
        ];
        let mut out = Vec::new();
        write_diagnostics_to_stderr(&diagnostics, ColorSupport::None, &mut out)
            .expect("writing to a Vec cannot fail");
        assert_eq!(
            String::from_utf8(out).expect("the test wrote UTF-8"),
            "Error: one\ntwo\nWarning: three\n"
        );
    }

    #[test]
    fn an_empty_batch_writes_nothing() {
        let mut out = Vec::new();
        write_diagnostics_to_stderr(&[], ColorSupport::Ansi, &mut out).expect("no lines to write");
        assert!(out.is_empty());
    }

    #[test]
    fn the_kinds_are_the_originals_union_members() {
        assert_eq!(RuntimeDiagnosticKind::Info.as_str(), "info");
        assert_eq!(RuntimeDiagnosticKind::Warning.as_str(), "warning");
        assert_eq!(RuntimeDiagnosticKind::Error.as_str(), "error");
    }
}
