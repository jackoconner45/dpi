// The YAML block at the top of a markdown file: a skill's metadata, a prompt template's description.
//
// `utils/frontmatter.ts`. The frontmatter is the text between a leading `---` line and the next one,
// parsed as YAML; the body is everything after it, trimmed. Two details matter and are easy to get
// wrong:
//
//   * **The delimiters are found after newline normalization and BOM stripping**, so a CRLF file and a
//     UTF-8 BOM do not hide the block.
//   * **The closing delimiter is searched from byte 3 of the whole document**, not from the end of the
//     first line, so the search is `\n---` anywhere after the opening dashes. A block with no closing
//     delimiter is not frontmatter at all: the whole document is the body.
//
// A missing block parses to an empty object, which is why `parseFrontmatter` answers `{}` rather than
// an error. A malformed one is a [`YamlError`]: `core/skills.ts` and `core/prompt-templates.ts` both
// turn that into a diagnostic instead of a crash, so it has to surface.

use crate::text::strip_bom;
use crate::utils::yaml::{YamlError, parse_yaml};

use dpi_ai_core::JsonValue;

/// A markdown file's frontmatter and the body after it.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedFrontmatter {
    /// The parsed block, or `null` when the document had none.
    pub frontmatter: JsonValue,
    /// The body with the block removed, trimmed.
    pub body: String,
}

/// `parseFrontmatter`: the parsed block and the body.
///
/// The block's shape is the caller's business - a skill reads `description`, a template reads
/// `argument-hint` - so it comes back as a [`JsonValue`] rather than a typed struct; a caller that
/// wants a field reads it off the object.
pub fn parse_frontmatter(content: &str) -> Result<ParsedFrontmatter, YamlError> {
    let (yaml_string, body) = extract_frontmatter(content);
    match yaml_string {
        None => Ok(ParsedFrontmatter {
            frontmatter: empty_object(),
            body,
        }),
        // `parse(...) ?? {}`: an empty or comment-only block parses to null, which the original
        // treats as no frontmatter.
        Some(yaml) => Ok(ParsedFrontmatter {
            frontmatter: match parse_yaml(&yaml)? {
                JsonValue::Null => empty_object(),
                other => other,
            },
            body,
        }),
    }
}

/// `stripFrontmatter`: the body alone, refusing a block that is not the YAML subset.
///
/// The original's `stripFrontmatter` calls `parseFrontmatter`, so a malformed block throws there too;
/// the error is returned here rather than swallowed for the same reason.
pub fn strip_frontmatter(content: &str) -> Result<String, YamlError> {
    Ok(parse_frontmatter(content)?.body)
}

/// The block's YAML text and the body, as `extractFrontmatter` splits them.
fn extract_frontmatter(content: &str) -> (Option<String>, String) {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let normalized = strip_bom(&normalized);

    if !normalized.starts_with("---") {
        return (None, normalized.to_owned());
    }
    // The closing delimiter is `\n---` anywhere from byte 3, so a `---` later on the first line is
    // part of the YAML, not the close.
    let Some(end_index) = normalized
        .get(3..)
        .and_then(|rest| rest.find("\n---").map(|offset| offset + 3))
    else {
        return (None, normalized.to_owned());
    };

    (
        Some(normalized.get(4..end_index).unwrap_or_default().to_owned()),
        normalized
            .get(end_index + 4..)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    )
}

/// The `{}` a document without frontmatter answers.
fn empty_object() -> JsonValue {
    JsonValue::Object(dpi_ai_core::JsonObject::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    use dpi_ai_core::JsonValue;

    fn field(frontmatter: &JsonValue, key: &str) -> Option<String> {
        frontmatter
            .as_object()
            .and_then(|object| object.get(key))
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
    }

    #[test]
    fn a_block_is_parsed_and_the_body_trimmed() {
        let parsed = parse_frontmatter(
            "---\nname: valid-skill\ndescription: A skill.\n---\n\n# Title\n\nBody.\n",
        )
        .unwrap();
        assert_eq!(
            field(&parsed.frontmatter, "name"),
            Some("valid-skill".to_owned())
        );
        assert_eq!(
            field(&parsed.frontmatter, "description"),
            Some("A skill.".to_owned())
        );
        assert_eq!(parsed.body, "# Title\n\nBody.");
    }

    #[test]
    fn a_document_without_a_block_is_all_body() {
        let parsed = parse_frontmatter("# No Frontmatter\n\nThis is a body.\n").unwrap();
        assert_eq!(parsed.frontmatter, empty_object());
        // Untrimmed: only the branch that removes a block trims the body.
        assert_eq!(parsed.body, "# No Frontmatter\n\nThis is a body.\n");
    }

    #[test]
    fn an_unclosed_block_is_all_body() {
        let parsed = parse_frontmatter("---\nname: open\n\nbody\n").unwrap();
        assert_eq!(parsed.frontmatter, empty_object());
        // Not trimmed: the original answers `normalized` as it came when no closing delimiter exists.
        assert_eq!(parsed.body, "---\nname: open\n\nbody\n");
    }

    #[test]
    fn crlf_and_a_bom_do_not_hide_the_block() {
        let parsed = parse_frontmatter("\u{FEFF}---\r\nname: x\r\n---\r\n\r\nbody\r\n").unwrap();
        assert_eq!(field(&parsed.frontmatter, "name"), Some("x".to_owned()));
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn a_missing_block_leaves_an_empty_body() {
        let parsed = parse_frontmatter("---\nname: x\n---\n").unwrap();
        assert_eq!(field(&parsed.frontmatter, "name"), Some("x".to_owned()));
        assert_eq!(parsed.body, "");
    }

    #[test]
    fn a_malformed_block_is_an_error_rather_than_an_empty_object() {
        assert!(parse_frontmatter("---\nname: x\ndescription: [unclosed\n---\n\nbody\n").is_err());
    }

    #[test]
    fn strip_returns_the_body() {
        assert_eq!(
            strip_frontmatter("---\nname: x\n---\n\nbody\n").unwrap(),
            "body"
        );
    }

    #[test]
    fn a_multiline_description_keeps_its_newlines() {
        let parsed = parse_frontmatter(
            "---\nname: m\ndescription: |\n  One line.\n  Two lines.\n---\n\nbody\n",
        )
        .unwrap();
        assert_eq!(
            field(&parsed.frontmatter, "description"),
            Some("One line.\nTwo lines.\n".to_owned())
        );
    }
}
