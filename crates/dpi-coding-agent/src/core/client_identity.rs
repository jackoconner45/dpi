// How the coding agent identifies itself to providers.
//
// `core/client-identity.ts` is one function: the identity `dpi-ai` merges into every request, a
// detailed `User-Agent` carrying dpi's own version and dpi's attribution as a CLI agent.
//
// The version comes from the package's own `package.json`, which `config.ts` derives once at module
// load. A Rust module does not read a file at load, so the version is the argument here and
// [`load_client_identity`] is the read for a caller that wants the original's behaviour. That is
// the same split `config.rs` makes for every other derived constant.

use std::path::Path;

use dpi_ai_core::{ClientAttribution, ClientIdentity, Extra, UserAgentMode, UserAgentPreset};

use crate::config::PackageInfo;

/// The identity the original's `getClientIdentity()` returns, for a given version.
///
/// All three members are explicit rather than left to `dpi-ai`'s defaults: the mode is `detailed`
/// (the default, but stated), the version is dpi's own, and the attribution is
/// [`ClientAttribution::dpi`], which a provider may still turn off by merging `attribution: null`.
#[must_use]
pub fn get_client_identity(version: impl Into<String>) -> ClientIdentity {
    ClientIdentity {
        user_agent: Some(UserAgentMode::Named(UserAgentPreset::Detailed)),
        attribution: Some(Some(ClientAttribution::dpi())),
        version: Some(version.into()),
        extra: Extra::new(),
    }
}

/// [`get_client_identity`] with the version read from a `package.json`.
///
/// The original reads its own package's file once at module load, falling back to `"0.0.0"` when it
/// has no `version`; [`PackageInfo::load`] applies the same rules, including its refusal to run with
/// a `package.json` that exists and cannot be read.
///
/// # Errors
///
/// Returns the read or parse error for a `package.json` that exists, as [`PackageInfo::load`] does.
pub fn load_client_identity(package_json_path: &Path) -> Result<ClientIdentity, String> {
    let info = PackageInfo::load(package_json_path)?;
    Ok(get_client_identity(info.version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_is_detailed_versioned_and_attributed_to_pi() {
        let identity = get_client_identity("1.2.3");
        assert_eq!(
            identity.user_agent,
            Some(UserAgentMode::Named(UserAgentPreset::Detailed))
        );
        assert_eq!(identity.version.as_deref(), Some("1.2.3"));
        assert_eq!(identity.attribution, Some(Some(ClientAttribution::dpi())));
    }

    #[test]
    fn the_wire_shape_is_the_originals_three_members() {
        let identity = get_client_identity("1.2.3");
        // Compared as a value rather than as text: JSON member order is not part of the contract
        // (`dpi-ai` merges identities field by field), and the fixture's own identity is read the
        // same way.
        let text = serde_json::to_string(&identity).expect("an identity serialises");
        let value: serde_json::Value = serde_json::from_str(&text).expect("it round-trips");
        assert_eq!(
            value,
            serde_json::json!({
                "userAgent": "detailed",
                "version": "1.2.3",
                "attribution": {
                    "name": "dpi",
                    "url": "https://github.com/jackoconner45/dpi",
                    "categories": ["cli-agent"]
                }
            })
        );
    }

    #[test]
    fn a_missing_package_json_falls_back_to_the_default_version() {
        let identity = load_client_identity(Path::new("/nonexistent/package.json"))
            .expect("an absent file is not an error");
        assert_eq!(
            identity.version.as_deref(),
            Some(crate::config::MIRRORED_VERSION)
        );
    }
}
