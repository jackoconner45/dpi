// dpi's own `User-Agent`, the detailed form dpi-ai sends to providers.
//
// `utils/pi-user-agent.ts` is one line: `formatUserAgent({ userAgent: "detailed", version })`.
// The formatting itself lives in `dpi-ai-core`, where the runtime description is an argument rather
// than a `process` read - `docs/PLAN.md` forbids a library from reading the host's platform. So this
// module is the named identity, and the caller supplies the runtime.

use dpi_ai_core::{ClientIdentity, Runtime, UserAgentMode, UserAgentPreset, format_user_agent};

/// `getPiUserAgent`: the detailed `User-Agent` for `version`.
///
/// `runtime` is the host's platform, architecture and runtime description. The original reads them
/// from `process`; here `Runtime::host()` produces the same values for a caller that wants the
/// original's answer, and `None` is the original's "outside a runtime" branch, `(browser)`.
#[must_use]
pub fn get_dpi_user_agent(version: &str, runtime: Option<&Runtime>) -> String {
    let identity = ClientIdentity {
        user_agent: Some(UserAgentMode::Named(UserAgentPreset::Detailed)),
        version: Some(version.to_owned()),
        ..ClientIdentity::default()
    };
    format_user_agent(Some(&identity), runtime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_agent_is_the_detailed_pi_form() {
        let runtime = Runtime::new("linux", "x64", Some(("node", "v26.7.0")));
        assert_eq!(
            get_dpi_user_agent("1.2.3", Some(&runtime)),
            "dpi/1.2.3 (linux; node/v26.7.0; x64)"
        );
    }

    #[test]
    fn an_unknown_runtime_is_the_browser_form() {
        assert_eq!(get_dpi_user_agent("1.2.3", None), "dpi/1.2.3 (browser)");
    }
}
