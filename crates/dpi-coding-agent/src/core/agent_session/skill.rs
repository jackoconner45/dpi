// Skill blocks: the wrapper a `/skill:name args` prompt expands into, and how it is read back.
//
// A skill command is text, not a protocol: the session replaces `/skill:review the docs` with a
// `<skill name location>` block holding the skill's body, followed by the user's arguments. The model
// reads that as ordinary prompt text, and `parseSkillBlock` exists so a replay or a renderer can
// recover the three parts. Both directions are here because they share one grammar: the writer emits
// what the reader accepts, and a change to either is a change to the format.

use crate::utils::frontmatter::strip_frontmatter;

/// The three parts of an expanded skill command, `ParsedSkillBlock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSkillBlock {
    /// The skill's name.
    pub name: String,
    /// The skill file's path, as the block recorded it.
    pub location: String,
    /// The skill body.
    pub content: String,
    /// The arguments the user typed after the command, when there were any.
    pub user_message: Option<String>,
}

/// Reads a skill block back, or `None` when `text` is not one.
///
/// The grammar is the writer's: a line `<skill name="…" location="…">`, a newline, the body, a
/// newline, `</skill>` at the very end, and optionally a blank line and the user's message. The body
/// is matched lazily so a skill whose body mentions `</skill>` in prose still parses at the *last*
/// closing tag, which is what the original's `[\s\S]*?` does with its anchored tail.
#[must_use]
pub fn parse_skill_block(text: &str) -> Option<ParsedSkillBlock> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let (name, rest) = rest.split_once("\" location=\"")?;
    let (location, rest) = rest.split_once("\">\n")?;
    // The tail is the last closing tag, so a body containing one is body text.
    let end = rest.rfind("\n</skill>")?;
    let content = &rest[..end];
    let tail = &rest[end + "\n</skill>".len()..];
    // `(?:\n\n([\s\S]+))?$`: anything after the tag must be a blank line and a non-empty message.
    let user_message = match tail.strip_prefix("\n\n") {
        Some(message) => {
            let trimmed = message.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        // A tail that is not a blank line plus a message is not a skill block at all: the original's
        // anchored `$` fails, which is how a plain prompt that merely starts with `<skill` is left
        // alone rather than half-parsed.
        None if tail.is_empty() => None,
        None => return None,
    };
    Some(ParsedSkillBlock {
        name: name.to_owned(),
        location: location.to_owned(),
        content: content.to_owned(),
        user_message,
    })
}

/// Builds the text a `/skill:name` command expands to.
///
/// The body is the skill file with its frontmatter stripped, trimmed, and prefixed with the line that
/// tells the model where relative references point. The arguments follow after a blank line when the
/// user supplied any, which is the same shape [`parse_skill_block`] reads back.
#[must_use]
pub fn build_skill_block(
    name: &str,
    file_path: &str,
    base_dir: &str,
    body: &str,
    args: &str,
) -> String {
    // A body with unparseable frontmatter is used whole: the frontmatter block is metadata, and a skill
    // whose metadata is malformed is still a skill the user asked for.
    let stripped = strip_frontmatter(body).unwrap_or_else(|_| body.to_owned());
    let body = stripped.trim();
    let block = format!(
        "<skill name=\"{name}\" location=\"{file_path}\">\nReferences are relative to {base_dir}.\n\n{body}\n</skill>"
    );
    if args.is_empty() {
        block
    } else {
        format!("{block}\n\n{args}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_with_arguments_round_trips() {
        let text = build_skill_block(
            "review",
            "/s/skills/review.md",
            "/s/skills",
            "body",
            "the docs",
        );
        let parsed = parse_skill_block(&text).expect("the writer's output parses");
        assert_eq!(parsed.name, "review");
        assert_eq!(parsed.location, "/s/skills/review.md");
        assert_eq!(
            parsed.content,
            "References are relative to /s/skills.\n\nbody"
        );
        assert_eq!(parsed.user_message.as_deref(), Some("the docs"));
    }

    #[test]
    fn a_block_without_arguments_has_no_message() {
        let text = build_skill_block("x", "/a", "/b", "body", "");
        let parsed = parse_skill_block(&text).expect("parses");
        assert_eq!(parsed.user_message, None);
    }

    #[test]
    fn plain_text_is_not_a_block() {
        assert_eq!(parse_skill_block("just a prompt"), None);
        // A prefix is not enough: the closing tag and its anchor decide it.
        assert_eq!(
            parse_skill_block("<skill name=\"a\" location=\"b\">\nbody"),
            None
        );
    }

    #[test]
    fn a_body_containing_a_closing_tag_parses_at_the_last_one() {
        let text = "<skill name=\"a\" location=\"b\">\nmentions \n</skill> in prose\n</skill>";
        let parsed = parse_skill_block(text).expect("parses");
        assert_eq!(parsed.content, "mentions \n</skill> in prose");
    }

    #[test]
    fn frontmatter_is_stripped_from_the_body() {
        let text = build_skill_block("a", "/a", "/b", "---\nname: a\n---\nbody", "");
        assert!(text.contains("\n\nbody\n</skill>"));
        assert!(!text.contains("name: a"));
    }
}
