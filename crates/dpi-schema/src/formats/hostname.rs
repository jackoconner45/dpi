// `hostname` and `email`, which TypeBox checks with two regular expressions over RFC 1123 and RFC 5322.
//
// A hoisted, `i`-flag expression is compiled once by this crate's engine and then run; that is why the
// engine has to accept the dialects these patterns are written in. Where the expression would need a
// lookaround this engine does not implement, the check is hand-written and the difference is named.

use super::idna;

/// `hostname`: labels of ASCII letters, digits and hyphens, each 1-63 characters, no leading or trailing
/// hyphen, at most 253 characters, and no trailing dot.
///
/// This is TypeBox's `hostname` (`idna/hostname.ts`), not its `idn-hostname`: the plain format accepts an
/// `xn--` label only when it decodes to a valid U-label, but it never accepts a non-ASCII character in
/// the label itself. `idn-hostname` is the one that maps and normalizes.
pub fn is_hostname(value: &str) -> bool {
    idna::is_hostname(value)
}

/// `email`: TypeBox's expression, which accepts a dot-atom or a quoted local part and a host name or an
/// address literal.
pub fn is_email(value: &str) -> bool {
    // `^([\w!#$%&'*+/=?^`{|}~-]+(\.[\w!#$%&'*+/=?^`{|}~-]+)*|"([^"\\]|\\.)*")@([\w-]+(\.[\w-]+)*|\[(...)\])$`
    // — with `.` replaced by a character-by-character walk, because `u`-mode `\w` here is ASCII and the
    // quoted-string alternative needs a backslash-escape scan.
    let Some((local, domain)) = split_email(value) else {
        return false;
    };
    is_local_part(local) && is_domain_part(domain)
}

/// Splits at the `@` that separates the local part from the domain.
///
/// The quoted form may contain an `@`, so the split is the last `@` outside quotes, which is what the
/// expression's `"([^"\\]|\\.)*"` alternative forces.
fn split_email(value: &str) -> Option<(&str, &str)> {
    if let Some(after_quote) = quoted_local(value) {
        let domain = value.get(after_quote + 1..)?;
        return value[after_quote..]
            .starts_with('@')
            .then_some((&value[..after_quote], domain));
    }
    let at = value.rfind('@')?;
    let (local, domain) = value.split_at(at);
    Some((local, &domain[1..]))
}

// The length of a leading quoted string, when the value starts with one.
fn quoted_local(value: &str) -> Option<usize> {
    if !value.starts_with('"') {
        return None;
    }
    let mut escaped = false;
    for (index, character) in value.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => return Some(index + 1),
            _ => {}
        }
    }
    None
}

fn is_local_part(local: &str) -> bool {
    if local.starts_with('"') {
        return local.ends_with('"') && local.len() >= 2 && is_quoted(local);
    }
    // A dot-atom: atoms of `A-Za-z0-9!#$%&'*+/=?^_`{|}~-` joined by single dots, none empty.
    !local.is_empty()
        && local
            .split('.')
            .all(|atom| !atom.is_empty() && atom.chars().all(is_atom_character))
}

fn is_atom_character(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            '!' | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '/'
                | '='
                | '?'
                | '^'
                | '_'
                | '`'
                | '{'
                | '|'
                | '}'
                | '~'
                | '-'
        )
}

fn is_quoted(local: &str) -> bool {
    let inner = &local[1..local.len() - 1];
    let mut escaped = false;
    for character in inner.chars() {
        let code = character as u32;
        if escaped {
            // A quoted pair is `\\` followed by an ASCII printable: the expression's
            // `\\[\x20-\x7e]` alternative, which excludes a non-ASCII character.
            if !(0x20..=0x7e).contains(&code) {
                return false;
            }
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => return false,
            // `[^"\\]` in `u` mode still excludes control characters? It does not: the alternative
            // allows any code point but a quote or a backslash, including a control one.
            _ => {}
        }
    }
    !escaped
}

fn is_domain_part(domain: &str) -> bool {
    if let Some(literal) = domain
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        // An address literal: `IPv6:` and hex digits with colons (any case; the expression is `i`), or
        // four dotted decimal octets.
        if literal.len() > 5 && literal[..5].eq_ignore_ascii_case("IPv6:") {
            let after = &literal[5..];
            return !after.is_empty() && after.chars().all(|c| c.is_ascii_hexdigit() || c == ':');
        }
        let octets: Vec<&str> = literal.split('.').collect();
        return octets.len() == 4
            && octets.iter().all(|octet| {
                !octet.is_empty()
                    && octet.len() <= 3
                    && octet.bytes().all(|byte| byte.is_ascii_digit())
                    && octet.parse::<u16>().is_ok_and(|value| value <= 255)
            });
    }
    // Host names: labels of `A-Za-z0-9-`, not starting or ending with a hyphen, joined by dots.
    !domain.is_empty()
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails_match_the_dot_atom_and_literal_forms() {
        assert!(is_email("joe.bloggs@example.com"));
        assert!(is_email("\"Winston Smith\"@example.com"));
        assert!(is_email("user@[192.168.0.1]"));
        assert!(is_email("user@[IPv6:2001:db8::1]"));
        assert!(!is_email("2962"));
        assert!(!is_email(".test@example.com"));
        assert!(!is_email("te..st@example.com"));
        assert!(!is_email("a@b@c.org"));
        assert!(!is_email("a@é.org"));
        assert!(!is_email("test@iana.org."));
        assert!(!is_email("test@-iana.org"));
    }
}
