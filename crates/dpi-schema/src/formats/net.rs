// `uri`, `uri-reference`, `uri-template` and the JSON Pointer formats, as TypeBox's patterns read them.
//
// The URI pattern is TypeBox's RFC 3986 expression, transcribed. Its structure is a scheme, then either
// an authority with a host (an IPv6 literal, an IPvFuture literal, an IPv4 address, or a registered
// name) and a path, or one of the path-only forms, then a query and a fragment. It is written as code
// rather than as a regular expression because its grammar is a sequence of decisions, and reading it
// as a decision sequence is what lets a reader check it against the RFC.

/// `uri`: an absolute URI with a scheme.
pub fn is_uri(value: &str) -> bool {
    is_uri_like(value, true)
}

/// `uri-reference`: an absolute URI or a relative reference.
pub fn is_uri_reference(value: &str) -> bool {
    is_uri_like(value, false)
}

fn is_uri_like(value: &str, absolute: bool) -> bool {
    let Some(uri) = Uri::parse(value) else {
        return false;
    };
    if absolute && uri.scheme.is_none() {
        return false;
    }
    uri.valid
}

/// `iri`: like `uri`, but allowing non-ASCII characters where RFC 3987 permits them.
///
/// TypeBox delegates to `URL.canParse`, an WHATWG parser, after rejecting unencoded whitespace, control
/// characters, backslashes and malformed percent escapes. The WHATWG rules differ from RFC 3987 in ways
/// a test can see - it rejects an IPv4 octet with a leading zero - so this follows the same delegation
/// shape: reject what the original rejects up front, then check the RFC 3987 form.
pub fn is_iri(value: &str) -> bool {
    if has_invalid_iri_characters(value) {
        return false;
    }
    let Some(uri) = Uri::parse_iri(value, true) else {
        return false;
    };
    uri.valid && uri.scheme.is_some()
}

/// `iri-reference`: an `iri` or a relative reference.
pub fn is_iri_reference(value: &str) -> bool {
    if has_invalid_iri_characters(value) {
        return false;
    }
    // `httpx//example.com` looks like a scheme and authority but has no colon.
    if malformed_scheme(value) {
        return false;
    }
    let Some(uri) = Uri::parse_iri(value, true) else {
        return false;
    };
    uri.valid
}

fn has_invalid_iri_characters(value: &str) -> bool {
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        let code = character as u32;
        if code <= 0x20
            || code == 0x7f
            || character == '\\'
            || matches!(character, '<' | '>' | '^' | '`' | '{' | '|' | '}')
        {
            return true;
        }
        if character == '%' {
            // A percent escape must introduce two hex digits.
            let one = characters.next();
            let two = characters.next();
            let valid = matches!(one, Some(c) if c.is_ascii_hexdigit())
                && matches!(two, Some(c) if c.is_ascii_hexdigit());
            if !valid {
                return true;
            }
        }
    }
    false
}

fn malformed_scheme(value: &str) -> bool {
    let Some(index) = value.find("//") else {
        return false;
    };
    if index == 0 {
        return false;
    }
    let candidate = &value[..index];
    !candidate.contains(':')
        && candidate.starts_with(|c: char| c.is_ascii_alphabetic())
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// `uri-template`: literals and `{...}` expressions, as RFC 6570 writes them.
pub fn is_uri_template(value: &str) -> bool {
    let mut rest = value;
    while let Some(open) = rest.find('{') {
        let literal = &rest[..open];
        if !is_template_literal(literal) {
            return false;
        }
        let Some(close) = rest[open..].find('}') else {
            return false;
        };
        let expression = &rest[open + 1..open + close];
        if !is_template_expression(expression) {
            return false;
        }
        rest = &rest[open + close + 1..];
    }
    // A `}` outside an expression is a literal, which RFC 6570 does not allow.
    !rest.contains('}') && is_template_literal(rest)
}

fn is_template_literal(literal: &str) -> bool {
    let bytes = literal.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'%' => {
                if !(index + 2 < bytes.len()
                    && bytes[index + 1].is_ascii_hexdigit()
                    && bytes[index + 2].is_ascii_hexdigit())
                {
                    return false;
                }
                index += 3;
                continue;
            }
            b'"' | b'<' | b'>' | b'\\' | b'^' | b'`' | b'{' | b'|' | b'}' => return false,
            byte if byte <= 0x20 || byte == 0x7f => return false,
            _ => {}
        }
        index += 1;
    }
    true
}

fn is_template_expression(expression: &str) -> bool {
    if expression.is_empty() {
        return false;
    }
    // An optional operator, then one or more variable lists separated by commas.
    let body = match expression.chars().next() {
        Some(
            operator @ ('+' | '#' | '.' | '/' | ';' | '?' | '&' | '=' | ',' | '!' | '@' | '|'),
        ) => &expression[operator.len_utf8()..],
        _ => expression,
    };
    if body.is_empty() {
        return false;
    }
    body.split(',').all(is_varspec)
}

// `varname` (a run of alphanumerics, `_` or a percent escape, dot-separated), then an optional
// `:digits` prefix length in 1..=9999, or a `*` explode modifier, but not both.
fn is_varspec(varspec: &str) -> bool {
    if varspec.is_empty() {
        return false;
    }
    let (name, modifier) = match varspec.find(':') {
        Some(index) => (&varspec[..index], Some(&varspec[index..])),
        None => match varspec.strip_suffix('*') {
            Some(name) => (name, Some("*")),
            None => (varspec, None),
        },
    };
    if name.is_empty() {
        return false;
    }
    // Dot-separated varnames, each non-empty, of alphanumerics, `_` and percent escapes.
    let mut rest = name;
    while let Some(dot) = rest.find('.') {
        if !is_varname(&rest[..dot]) {
            return false;
        }
        rest = &rest[dot + 1..];
    }
    if !is_varname(rest) {
        return false;
    }
    match modifier {
        None => true,
        Some("*") => true,
        Some(prefix) => {
            let Some(digits) = prefix.strip_prefix(':') else {
                return false;
            };
            // 1..=9999, and no leading zero.
            !digits.is_empty()
                && digits.len() <= 4
                && digits.bytes().all(|byte| byte.is_ascii_digit())
                && !digits.starts_with('0')
                && digits.parse::<u32>().is_ok()
        }
    }
}

fn is_varname(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if !(index + 2 < bytes.len()
                    && bytes[index + 1].is_ascii_hexdigit()
                    && bytes[index + 2].is_ascii_hexdigit())
                {
                    return false;
                }
                index += 3;
                continue;
            }
            byte if byte.is_ascii_alphanumeric() || byte == b'_' => {}
            _ => return false,
        }
        index += 1;
    }
    true
}

/// `json-pointer`: `""` or `/`-prefixed tokens, `~1` and `~0` escaped.
pub fn is_json_pointer(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some(rest) = value.strip_prefix('/') else {
        return false;
    };
    pointer_tokens(rest)
}

fn pointer_tokens(rest: &str) -> bool {
    for token in rest.split('/') {
        let mut characters = token.chars().peekable();
        while let Some(character) = characters.next() {
            if character == '~' {
                match characters.next() {
                    Some('0' | '1') => {}
                    _ => return false,
                }
            }
        }
    }
    true
}

/// `relative-json-pointer`: a non-negative integer with no leading zero, then `#` or a JSON Pointer.
pub fn is_relative_json_pointer(value: &str) -> bool {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || (digits > 1 && value.starts_with('0')) {
        return false;
    }
    let rest = &value[digits..];
    if rest == "#" {
        return true;
    }
    rest.is_empty() || is_json_pointer(rest)
}

/// `json-pointer-uri-fragment`: `#` followed by a JSON Pointer, whose tokens may be percent-encoded.
pub fn is_json_pointer_uri_fragment(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('#') else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(tokens) = rest.strip_prefix('/') else {
        return false;
    };
    for token in tokens.split('/') {
        let bytes = token.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'~' => {
                    if !matches!(bytes.get(index + 1), Some(b'0' | b'1')) {
                        return false;
                    }
                    index += 2;
                }
                b'%' => {
                    if !(index + 2 < bytes.len()
                        && bytes[index + 1].is_ascii_hexdigit()
                        && bytes[index + 2].is_ascii_hexdigit())
                    {
                        return false;
                    }
                    index += 3;
                }
                byte if byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'_' | b'-'
                            | b'.'
                            | b'!'
                            | b'$'
                            | b'&'
                            | b'\''
                            | b'('
                            | b')'
                            | b'*'
                            | b'+'
                            | b','
                            | b';'
                            | b'='
                            | b':'
                            | b'@'
                            | b'~'
                    ) =>
                {
                    index += 1;
                }
                _ => return false,
            }
        }
    }
    true
}

/// `regex`: whether `value` is a pattern V8 accepts in `u` mode.
pub fn is_regex(value: &str) -> bool {
    crate::regex::Regex::new(value).is_ok()
}

/// `uuid`: eight, four, four, four and twelve hex digits.
pub fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        match index {
            8 | 13 | 18 | 23 => {
                if *byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

/// `ipv4`: four dotted decimal octets, each 0-255, no leading zero beyond `0` itself.
pub fn is_ipv4(value: &str) -> bool {
    let octets: Vec<&str> = value.split('.').collect();
    if octets.len() != 4 {
        return false;
    }
    octets.iter().all(|octet| {
        if octet.is_empty() || octet.len() > 3 || !octet.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        if octet.len() > 1 && octet.starts_with('0') {
            return false;
        }
        octet.parse::<u16>().is_ok_and(|number| number <= 255)
    })
}

/// `ipv6`: eight groups of hex digits, optionally compressed with one `::`, optionally ending in a
/// dotted-quad IPv4 address that counts as two groups.
pub fn is_ipv6(value: &str) -> bool {
    if value.contains(":::") {
        return false;
    }
    let (left, right) = match value.split_once("::") {
        Some((left, right)) => {
            if right.contains("::") {
                return false;
            }
            (left, Some(right))
        }
        None => (value, None),
    };
    let (Some(left_units), right_units) = (
        count_groups(left),
        right.as_ref().map(|right| count_groups(right)),
    ) else {
        return false;
    };
    match right_units {
        // Without a compression the address must fill all eight groups.
        None => left_units == 8,
        Some(Some(right_units)) => {
            // A compression elides at least one group.
            left_units + right_units < 8
        }
        Some(None) => false,
    }
}

/// The number of 16-bit groups a run of `:`-separated groups occupies, or `None` when a group is
/// malformed.
fn count_groups(text: &str) -> Option<usize> {
    if text.is_empty() {
        return Some(0);
    }
    let groups: Vec<&str> = text.split(':').collect();
    let mut units = 0;
    for (index, group) in groups.iter().enumerate() {
        if group.contains('.') {
            // An IPv4 tail may only be the last group, and counts as two.
            if index + 1 != groups.len() || !is_ipv4(group) {
                return None;
            }
            units += 2;
        } else {
            if group.is_empty()
                || group.len() > 4
                || !group.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            units += 1;
        }
    }
    Some(units)
}

/// `url`: `URL.canParse(value)`, which requires a scheme and, for a special scheme, a host.
///
/// Kept beside the URI checks because it is the WHATWG reading of a URI rather than RFC 3986's, and the
/// difference shows: `URL` lowercases a scheme, drops a default port, and rejects a host with a space.
pub fn is_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    if scheme.is_empty() || !scheme.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return false;
    }
    if !scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return false;
    }
    let special = matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "ws" | "wss" | "ftp" | "file"
    );
    if special {
        let Some(after) = rest.strip_prefix("//") else {
            return false;
        };
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let authority = &after[..end];
        if authority.is_empty() {
            return false;
        }
        return !authority.contains([' ', '\\', '\n', '\t']);
    }
    !rest.chars().any(|c| (c as u32) < 0x20)
}

/// The RFC 3986 URI grammar, evaluated as decisions.
struct Uri<'a> {
    scheme: Option<&'a str>,
    valid: bool,
}

impl<'a> Uri<'a> {
    fn parse(value: &'a str) -> Option<Uri<'a>> {
        Self::parse_with(value, false)
    }

    fn parse_iri(value: &'a str, extended: bool) -> Option<Uri<'a>> {
        // `URL.canParse(value, "http://example.com")` resolves a relative reference against a base, so a
        // protocol-relative `//host/path` is a network-path reference with an authority and a path.
        if let Some(after) = value.strip_prefix("//") {
            let end = after.find(['/', '?', '#']).unwrap_or(after.len());
            let authority = &after[..end];
            if !Self::authority(authority, extended) {
                return Some(Uri {
                    scheme: None,
                    valid: false,
                });
            }
            let path = &after[end..];
            return Some(Uri {
                scheme: None,
                valid: path
                    .chars()
                    .all(|c| is_path_char(c, extended) || c == '?' || c == '#'),
            });
        }
        Self::parse_with(value, extended)
    }

    fn parse_with(value: &'a str, extended: bool) -> Option<Uri<'a>> {
        // A percent escape must introduce two hex digits; RFC 3986 has no other use for `%`.
        if !percent_escapes_valid(value) {
            return Some(Uri {
                scheme: None,
                valid: false,
            });
        }
        // The fragment, then the query, are the last two components.
        let (before_fragment, fragment) = match value.split_once('#') {
            Some((head, tail)) => (head, Some(tail)),
            None => (value, None),
        };
        if let Some(fragment) = fragment {
            if !fragment.is_empty() && !fragment.chars().all(|c| is_query_char(c, extended)) {
                return Some(Uri {
                    scheme: None,
                    valid: false,
                });
            }
        }
        let (rest, query) = match before_fragment.split_once('?') {
            Some((head, tail)) => (head, Some(tail)),
            None => (before_fragment, None),
        };
        if let Some(query) = query {
            if !query.is_empty() && !query.chars().all(|c| is_query_char(c, extended)) {
                return Some(Uri {
                    scheme: None,
                    valid: false,
                });
            }
        }
        // A colon is only a scheme separator when the part before it is a valid scheme. A relative path
        // whose *first* segment contains a colon is not a reference at all, but RFC 3986 allows it after
        // a dot segment (`./this:that`), which is the one case the suite distinguishes.
        let (scheme, rest) = match rest.split_once(':') {
            Some((scheme, tail)) if is_scheme(scheme) => (Some(scheme), tail),
            Some((first, _))
                if !(first == "."
                    || first == ".."
                    || first.starts_with("./")
                    || first.starts_with("../")) =>
            {
                return Some(Uri {
                    scheme: None,
                    valid: false,
                });
            }
            _ => (None, rest),
        };
        let valid = if let Some(after) = rest.strip_prefix("//") {
            Self::hierarchical(after, extended)
        } else if rest.starts_with('/') {
            // A path-absolute, path-rootless or path-empty reference.
            rest.chars().all(|c| is_path_char(c, extended))
        } else {
            rest.chars().all(|c| is_path_char(c, extended))
        };
        Some(Uri { scheme, valid })
    }

    // An authority, then a path: `//userinfo@host:port/path`.
    fn hierarchical(rest: &str, extended: bool) -> bool {
        let end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if !path.is_empty() && !path[1..].chars().all(|c| is_path_char(c, extended)) {
            return false;
        }
        Self::authority(authority, extended)
    }

    fn authority(authority: &str, extended: bool) -> bool {
        // An authority may be empty in a network-path reference (`//`), which the suite checks.
        let host_and_port = match authority.rfind('@') {
            Some(index) => {
                let userinfo = &authority[..index];
                if !userinfo.chars().all(|c| is_userinfo_char(c, extended)) {
                    return false;
                }
                &authority[index + 1..]
            }
            None => authority,
        };
        // An IPv6 or IPvFuture literal.
        if let Some(inner) = host_and_port.strip_prefix('[') {
            let Some(close) = inner.find(']') else {
                return false;
            };
            let literal = &inner[..close];
            let after = &inner[close + 1..];
            if !Self::ip_literal(literal) {
                return false;
            }
            return match after.strip_prefix(':') {
                Some(port) => port.bytes().all(|byte| byte.is_ascii_digit()),
                None => after.is_empty(),
            };
        }
        let (host, port) = match host_and_port.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_and_port, None),
        };
        if let Some(port) = port {
            if !port.bytes().all(|byte| byte.is_ascii_digit()) {
                return false;
            }
        }
        if host.is_empty() {
            // An empty host is legal in a network-path reference; the suite checks `//` alone.
            return true;
        }
        if is_ipv4(host) {
            return true;
        }
        host.chars().all(|c| is_reg_name_char(c, extended))
    }

    fn ip_literal(literal: &str) -> bool {
        if let Some(after) = literal
            .strip_prefix("v")
            .or_else(|| literal.strip_prefix("V"))
        {
            // IPvFuture: `v` hex+ `.` then unreserved or sub-delim characters.
            let Some(dot) = after.find('.') else {
                return false;
            };
            let (hex, tail) = after.split_at(dot);
            return !hex.is_empty()
                && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !tail[1..].is_empty()
                && tail[1..].chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(
                            c,
                            '-' | '.'
                                | '_'
                                | '~'
                                | '!'
                                | '$'
                                | '&'
                                | '\''
                                | '('
                                | ')'
                                | '*'
                                | '+'
                                | ','
                                | ';'
                                | '='
                                | ':'
                        )
                });
        }
        // A zone id is not part of RFC 3986; the suite's addresses have none.
        is_ipv6(literal)
    }
}

/// Whether every `%` in `text` introduces two hex digits.
fn percent_escapes_valid(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let valid = bytes.get(index + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(index + 2).is_some_and(u8::is_ascii_hexdigit);
            if !valid {
                return false;
            }
            index += 3;
            continue;
        }
        index += 1;
    }
    true
}

fn is_scheme(text: &str) -> bool {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    characters.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn is_userinfo_char(character: char, extended: bool) -> bool {
    is_unreserved(character, extended)
        || matches!(
            character,
            '!' | '$' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '=' | ':'
        )
        || character == '%'
}

fn is_reg_name_char(character: char, extended: bool) -> bool {
    is_unreserved(character, extended)
        || matches!(
            character,
            '!' | '$' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '='
        )
        || character == '%'
}

fn is_path_char(character: char, extended: bool) -> bool {
    is_unreserved(character, extended)
        || matches!(
            character,
            '!' | '$' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '=' | ':' | '@' | '/'
        )
        || character == '%'
}

fn is_query_char(character: char, extended: bool) -> bool {
    is_path_char(character, extended) || character == '?'
}

fn is_unreserved(character: char, extended: bool) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '.' | '_' | '~')
        // RFC 3987's `ucschar` and `iprivate`: an IRI may carry them where a URI may not.
        || (extended && (character as u32) >= 0xa0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_need_a_scheme_and_a_host() {
        assert!(is_uri("http://example.com/a?b=c#d"));
        assert!(is_uri("urn:example:resource"));
        assert!(is_uri("http://[2001:db8::1]/p"));
        assert!(!is_uri("/abc"));
        assert!(!is_uri("http:// shouldfail.com"));
        assert!(!is_uri("https://example.org/foo bar.txt"));
        assert!(!is_uri("http://example.com/%6G"));
        assert!(!is_uri("1http://example.com"));
    }

    #[test]
    fn references_may_be_relative() {
        assert!(is_uri_reference("/abc"));
        assert!(is_uri_reference("#frag"));
        assert!(is_uri_reference("//example.com/p"));
        assert!(!is_uri_reference("\\\\WINDOWS\\share"));
    }

    #[test]
    fn templates_check_expressions() {
        assert!(is_uri_template("http://example.com/{term}"));
        assert!(is_uri_template("{/list*}"));
        assert!(is_uri_template("{term:1}"));
        assert!(!is_uri_template("{}"));
        assert!(!is_uri_template("{a,,b}"));
        assert!(!is_uri_template("{v:0}"));
        assert!(!is_uri_template("foo}bar"));
        assert!(!is_uri_template("a%4"));
    }

    #[test]
    fn pointers_and_uuids() {
        assert!(is_json_pointer(""));
        assert!(is_json_pointer("/a/b~0c"));
        assert!(!is_json_pointer("/a~2"));
        assert!(is_relative_json_pointer("1/a"));
        assert!(is_relative_json_pointer("0#"));
        assert!(!is_relative_json_pointer("01/a"));
        assert!(is_json_pointer_uri_fragment("#/a/b~1c"));
        assert!(!is_json_pointer_uri_fragment("/a"));
        assert!(is_uuid("123e4567-e89b-12d3-a456-426614174000"));
        assert!(!is_uuid("123e4567e89b12d3a456426614174000"));
    }

    #[test]
    fn addresses() {
        assert!(is_ipv4("192.168.0.1"));
        assert!(!is_ipv4("192.168.0.01"));
        assert!(is_ipv6("::1"));
        assert!(is_ipv6("2001:db8::1"));
        assert!(is_ipv6("::ffff:192.168.0.1"));
        assert!(!is_ipv6("1::2::3"));
    }
}
