// Names that become SQL names or stored identities: object types, host kinds, tables, state
// definitions and jobs use npm package-name characters, lowercase, so `<host kind>:<object type>` is
// injective and readable (design §5, "Names").
//
// A name is a declaration input, so a bad one is a programming error: the original throws an `Error`
// whose message names the value and the allowed set, and so does this.

use crate::contracts::DeclarationError;

/// The characters a name may use: lowercase npm package-name characters. `:` cannot occur, so names
/// joined with it stay apart.
fn allowed(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'@' | b'/' | b'.' | b'_' | b'~' | b'-')
        })
}

/// Checks that `name` is a nonempty lowercase name of `[a-z0-9@/._~-]`; `what` names it in the error.
pub fn check_name(name: &str, what: &str) -> Result<(), DeclarationError> {
    if allowed(name) {
        return Ok(());
    }
    Err(DeclarationError::new(format!(
        "{what} {}: expected lowercase [a-z0-9@/._~-]",
        dpi_schema::json::stringify(&dpi_schema::Value::string(name))
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_every_allowed_character() {
        assert!(check_name("notes.store", "A contract name").is_ok());
        assert!(check_name("@acme/notes_v2~beta-1", "A contract name").is_ok());
        assert!(check_name("a0", "A contract name").is_ok());
    }

    #[test]
    fn refuses_empty_upper_case_and_what_a_sql_name_cannot_hold() {
        assert!(check_name("", "A contract name").is_err());
        assert!(check_name("Notes", "A contract name").is_err());
        assert!(check_name("notes:store", "A contract name").is_err());
        assert!(check_name("notes store", "A contract name").is_err());
    }

    #[test]
    fn the_error_names_the_value_as_json() {
        let error = check_name("Notes", "A contract name").unwrap_err();
        assert_eq!(
            error.message(),
            "A contract name \"Notes\": expected lowercase [a-z0-9@/._~-]"
        );
    }
}
