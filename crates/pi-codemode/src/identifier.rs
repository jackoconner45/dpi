// The identifier a script uses for a tool.
//
// Characters that are not valid in a JavaScript identifier become `_`, so `my-tool` is
// `tools.my_tool` as well as `tools["my-tool"]`, and `mcp__docs__search` stays itself. The empty
// name maps to `_` because a script has to be able to name it at all.

/// `toCodemodeIdentifier`: the identifier a script sees for a tool name.
pub fn to_identifier(name: &str) -> String {
    let mut identifier = std::string::String::with_capacity(name.len());
    for (index, character) in name.chars().enumerate() {
        let starts = character.is_ascii_alphabetic() || character == '_' || character == '$';
        let continues = starts || character.is_ascii_digit();
        let valid = if index == 0 { starts } else { continues };
        identifier.push(if valid { character } else { '_' });
    }
    if identifier.is_empty() {
        identifier.push('_');
    }
    identifier
}

/// Whether `name` is a JavaScript identifier: what a global's name has to be.
pub fn is_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    let starts = first.is_ascii_alphabetic() || first == '_' || first == '$';
    starts
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '$'
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_characters_become_underscores() {
        assert_eq!(to_identifier("my-tool"), "my_tool");
        assert_eq!(to_identifier("mcp__docs__search"), "mcp__docs__search");
        assert_eq!(to_identifier("1st"), "_st");
        assert_eq!(to_identifier("a.b"), "a_b");
        assert_eq!(to_identifier(""), "_");
        assert_eq!(to_identifier("日本語"), "___");
    }

    #[test]
    fn identifiers_are_checked_against_the_grammar() {
        assert!(is_identifier("echo"));
        assert!(is_identifier("_x$1"));
        assert!(!is_identifier(""));
        assert!(!is_identifier("1x"));
        assert!(!is_identifier("a-b"));
        assert!(!is_identifier("a.b"));
        assert!(!is_identifier("モデル"));
    }
}
