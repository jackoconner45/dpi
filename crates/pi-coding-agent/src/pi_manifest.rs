// The `pi` manifest a package.json may carry, and its reader.
//
// `core/pi-manifest.ts` reads a package's `package.json` and keeps the `pi` object that names the
// resources a package ships: extensions, skills, prompts and themes, plus where its changelog lives.
// The reader never fails: a missing file, invalid JSON, or a `pi` member that is not an object all
// mean "this package ships no resources".
//
// Only a field that is an array of strings is kept, and a field that is present but wrong is dropped
// rather than reported - the original's `every` check does exactly that, and a package with a
// malformed `pi.extensions` still loads its skills.

use std::path::Path;

use pi_ai_core::JsonValue;

use crate::text::strip_bom;

/// The resource fields the manifest may declare.
const RESOURCE_FIELDS: [&str; 4] = ["extensions", "skills", "prompts", "themes"];

/// What a package's `pi` member declares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PiManifest {
    /// `pi.extensions`: extension file paths or directories.
    pub extensions: Option<Vec<String>>,
    /// `pi.skills`: skill file paths or directories.
    pub skills: Option<Vec<String>>,
    /// `pi.prompts`: prompt template paths or directories.
    pub prompts: Option<Vec<String>>,
    /// `pi.themes`: theme paths or directories.
    pub themes: Option<Vec<String>>,
    /// `pi.changelogPath`: where this package's changelog is.
    pub changelog_path: Option<String>,
}

/// Reads `packageJsonPath` and returns its `pi` manifest, or `None` when it has none.
#[must_use]
pub fn read_pi_manifest(package_json_path: &Path) -> Option<PiManifest> {
    let content = std::fs::read_to_string(package_json_path).ok()?;
    parse_pi_manifest(&content)
}

/// The manifest a package.json's text carries, or `None` when it has none.
///
/// Kept apart from [`read_pi_manifest`] so a caller holding the text (a bundled package, a test)
/// parses it without a file.
#[must_use]
pub fn parse_pi_manifest(content: &str) -> Option<PiManifest> {
    let package = JsonValue::parse(strip_bom(content)).ok()?;
    let pi = package.get("pi")?;
    // A `pi` member that is not an object declares nothing; the `?` makes that "no manifest".
    pi.as_object()?;

    let mut manifest = PiManifest::default();
    for field in RESOURCE_FIELDS {
        let Some(entries) = pi.get(field) else {
            continue;
        };
        let Some(entries) = entries.as_array() else {
            continue;
        };
        let mut values = Vec::with_capacity(entries.len());
        let mut all_strings = true;
        for entry in entries {
            match entry.as_str() {
                Some(text) => values.push(text.to_owned()),
                None => {
                    all_strings = false;
                    break;
                }
            }
        }
        if !all_strings {
            continue;
        }
        match field {
            "extensions" => manifest.extensions = Some(values),
            "skills" => manifest.skills = Some(values),
            "prompts" => manifest.prompts = Some(values),
            _ => manifest.themes = Some(values),
        }
    }

    if let Some(path) = pi.get("changelogPath").and_then(JsonValue::as_str) {
        manifest.changelog_path = Some(path.to_owned());
    }

    Some(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_without_pi_has_no_manifest() {
        assert_eq!(parse_pi_manifest(r#"{"name":"x"}"#), None);
        assert_eq!(parse_pi_manifest(r#"{"pi":5}"#), None);
        assert_eq!(parse_pi_manifest("not json"), None);
    }

    #[test]
    fn an_empty_pi_object_yields_an_empty_manifest() {
        assert_eq!(
            parse_pi_manifest(r#"{"pi":{}}"#),
            Some(PiManifest::default())
        );
    }

    #[test]
    fn resource_fields_are_kept_only_when_every_entry_is_a_string() {
        let manifest = parse_pi_manifest(
            r#"{"pi":{"extensions":["a"],"skills":["b",1],"prompts":[],"themes":"x","changelogPath":"CHANGELOG.md"}}"#,
        )
        .expect("a pi object");
        assert_eq!(manifest.extensions, Some(vec!["a".to_owned()]));
        assert_eq!(manifest.skills, None);
        assert_eq!(manifest.prompts, Some(Vec::new()));
        assert_eq!(manifest.themes, None);
        assert_eq!(manifest.changelog_path.as_deref(), Some("CHANGELOG.md"));
    }

    #[test]
    fn a_byte_order_mark_is_ignored() {
        let manifest =
            parse_pi_manifest("\u{feff}{\"pi\":{\"themes\":[\"t\"]}}").expect("a manifest");
        assert_eq!(manifest.themes, Some(vec!["t".to_owned()]));
    }
}
