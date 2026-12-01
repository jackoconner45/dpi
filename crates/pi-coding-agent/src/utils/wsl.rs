// Whether this Linux is a Windows Subsystem for Linux, where Windows executables are reachable.
//
// `utils/wsl.ts`. Two sources, in the original's order: the environment (`WSL_DISTRO_NAME` or
// `WSLENV`, which the subsystem always sets) and, when neither is present, `/proc/version`'s
// Microsoft kernel marker.
//
// The environment is a trust boundary, so the map is a parameter rather than a `process.env` read: a
// caller that has its environment (the crate's convention) passes it, and one that does not gets a
// deliberately conservative answer.

use crate::resolve_config_value::EnvValues;

/// `isWSL`: whether the environment or the kernel says this is WSL.
///
/// `env` is `None` when the caller has not read its process environment; in that case only
/// `/proc/version` answers, which is the same answer the original gives when neither variable is set.
#[must_use]
pub fn is_wsl(env: Option<&EnvValues>) -> bool {
    env.is_some_and(env_marks_wsl) || kernel_marks_wsl()
}

/// Whether either WSL variable is present and non-empty, which is the original's `env.X ||` test.
#[must_use]
pub fn env_marks_wsl(env: &EnvValues) -> bool {
    has_value(env, "WSL_DISTRO_NAME") || has_value(env, "WSLENV")
}

/// Whether `/proc/version` carries the Microsoft kernel marker.
#[must_use]
pub fn kernel_marks_wsl() -> bool {
    match std::fs::read_to_string("/proc/version") {
        Ok(release) => {
            let lowercase = release.to_lowercase();
            lowercase.contains("microsoft") || lowercase.contains("wsl")
        }
        Err(_) => false,
    }
}

/// A present, non-empty environment value.
fn has_value(env: &EnvValues, key: &str) -> bool {
    env.get(key).is_some_and(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> EnvValues {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn either_wsl_variable_marks_the_host() {
        assert!(env_marks_wsl(&env(&[("WSL_DISTRO_NAME", "Ubuntu")])));
        assert!(env_marks_wsl(&env(&[("WSLENV", "PATH/l")])));
    }

    #[test]
    fn an_empty_variable_is_not_evidence() {
        // An empty value falls through to the kernel check, which is what the original's `env.X ||`
        // does; only a non-empty value is a fact.
        assert!(!env_marks_wsl(&env(&[("WSL_DISTRO_NAME", "")])));
    }

    #[test]
    fn an_unknown_environment_is_not_evidence() {
        assert!(!env_marks_wsl(&EnvValues::new()));
    }
}
