// The URL resolution `new URL(ref, base)` performs, which is how a `$ref` becomes an absolute URI.
//
// Every reference in a schema goes through this: `#/$defs/a` against the schema's base, a relative
// document name against the root, an `$id` against its parent. The original uses WHATWG `URL`, so the
// rules here are that algorithm's, restricted to what a schema URI can be: a hierarchical scheme, an
// authority, a path, a query and a fragment. There is no network access and nothing is fetched; the
// result is only a key into the resolver's maps.
//
// What is deliberately not here: percent-encoding normalisation beyond what `URL` does for the path
// (a space becomes `%20`, for instance), IDNA processing of a host name, and the special-scheme port
// defaulting. A schema base is a URI an author wrote, and the suite's documents use plain hosts.

/// `new URL(reference, base).href`, or `None` when `base` is not a hierarchical URI.
///
/// `None` is what the original's `try { new URL(...) } catch` catches for a URN base, and it then falls
/// back to a fragment-only reference.
pub fn resolve(reference: &str, base: &str) -> Option<String> {
    // A reference with its own scheme is already absolute: `new URL("http://x/", anything)` is itself.
    if let Some((scheme, rest)) = split_scheme(reference) {
        // A scheme but no authority and no path is still absolute (`urn:example:foo`).
        return Some(absolute(scheme, rest));
    }
    let base_parts = parse(base)?;
    if reference.starts_with("//") {
        // The reference carries its own authority, so the result is scheme, `//`, then that
        // authority: `new URL("//other/x", "https://example.com/y/z")` is `https://other/x`.
        return Some(format!(
            "{}://{}",
            base_parts.scheme,
            normalize_authority_path(reference, &base_parts)
        ));
    }
    if let Some(fragment) = reference.strip_prefix('#') {
        // The fragment is percent-encoded too, and `document()` already carries the base's own
        // fragment-free text: `new URL("#/a b", "https://example.com/x.json")` gains `#/a%20b`.
        return Some(format!(
            "{}#{}",
            base_parts.document(),
            escape_fragment(fragment)
        ));
    }
    if reference.starts_with('?') {
        return Some(format!("{}{}", base_parts.document(), reference));
    }
    if reference.is_empty() {
        return Some(base_parts.document());
    }
    Some(format!(
        "{}{}",
        base_parts.origin(),
        normalize_path(reference, &base_parts.path)
    ))
}

/// `decodeURIComponent`: percent-decoding that leaves malformed escapes alone.
///
/// `decodeURIComponent` throws on a malformed escape; the original would then fail the resolution. A
/// `$ref` fragment is decoded before it is walked as a JSON Pointer, so `#/a%20b` addresses `a b`.
pub fn decode_uri_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    // A percent-decoded fragment is a UTF-8 sequence in practice; an invalid one is left as replacement
    // characters rather than failing the whole compile.
    String::from_utf8_lossy(&out).into_owned()
}

/// `encodeURIComponent` for the characters a path segment may not contain.
pub fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

struct Parts {
    scheme: String,
    authority: Option<String>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

impl Parts {
    // The document URI: scheme, authority and path (no query, no fragment).
    fn document(&self) -> String {
        let mut out = self.origin();
        out.push_str(&self.path);
        if let Some(query) = &self.query {
            out.push('?');
            out.push_str(query);
        }
        out
    }

    // Scheme and authority only, which is what a resolved path is appended to.
    fn origin(&self) -> String {
        let mut out = format!("{}:", self.scheme);
        if let Some(authority) = &self.authority {
            out.push_str("//");
            out.push_str(authority);
        }
        out
    }
}

/// Splits `scheme:rest` when `scheme` is a valid URI scheme.
fn split_scheme(uri: &str) -> Option<(&str, &str)> {
    let colon = uri.find(':')?;
    let scheme = &uri[..colon];
    if scheme.is_empty() || !scheme.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    if !scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    Some((scheme, &uri[colon + 1..]))
}

fn absolute(scheme: &str, rest: &str) -> String {
    // An absolute URI is kept as written apart from the path escaping `URL` applies.
    let lower = scheme.to_ascii_lowercase();
    format!("{lower}:{rest}")
}

fn parse(uri: &str) -> Option<Parts> {
    let (scheme, rest) = split_scheme(uri)?;
    let mut parts = Parts {
        scheme: scheme.to_ascii_lowercase(),
        authority: None,
        path: String::new(),
        query: None,
        fragment: None,
    };
    let rest = match rest.strip_prefix("//") {
        Some(after) => {
            let end = after.find(['/', '?', '#']).unwrap_or(after.len());
            parts.authority = Some(after[..end].to_ascii_lowercase());
            &after[end..]
        }
        None => {
            // A URN and other opaque schemes have no hierarchical form to resolve against.
            return None;
        }
    };
    let (rest, fragment) = match rest.find('#') {
        Some(index) => (&rest[..index], Some(rest[index + 1..].to_string())),
        None => (rest, None),
    };
    let (path, query) = match rest.find('?') {
        Some(index) => (&rest[..index], Some(rest[index + 1..].to_string())),
        None => (rest, None),
    };
    parts.path = escape_path(path);
    parts.query = query;
    parts.fragment = fragment;
    Some(parts)
}

/// Resolves a relative path against a base path, as the WHATWG algorithm does: remove dot segments.
fn normalize_path(reference: &str, base_path: &str) -> String {
    let (path, suffix) = match reference.find(['?', '#']) {
        Some(index) => (&reference[..index], &reference[index..]),
        None => (reference, ""),
    };
    let merged = if let Some(absolute) = path.strip_prefix('/') {
        format!("/{absolute}")
    } else if base_path.is_empty() {
        format!("/{path}")
    } else {
        let directory = match base_path.rfind('/') {
            Some(index) => &base_path[..=index],
            None => "/",
        };
        format!("{directory}{path}")
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in merged.split('/') {
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    let mut out = segments.join("/");
    // A path that ended with `.` or `..` keeps its trailing slash; the split above dropped the empty
    // tail, so it is added back when the input asked for a directory.
    let trailing = merged.ends_with('/') || merged.ends_with("/.") || merged.ends_with("/..");
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    format!("{}{}", escape_path(&out), suffix)
}

fn normalize_authority_path(reference: &str, base: &Parts) -> String {
    // `//host/path`: the authority comes from the reference, the path resolution from the base.
    let after = &reference[2..];
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = after[..end].to_ascii_lowercase();
    let rest = &after[end..];
    format!("{authority}{}", normalize_path(rest, &base.path))
}

/// Percent-encodes a path the way `URL` does: spaces and the characters a path may not carry.
fn escape_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for character in path.chars() {
        match character {
            ' ' => out.push_str("%20"),
            '"' => out.push_str("%22"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '`' => out.push_str("%60"),
            '{' => out.push_str("%7B"),
            '}' => out.push_str("%7D"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("%{:02X}", character as u32));
            }
            character => out.push(character),
        }
    }
    out
}

/// Percent-encodes a fragment the way `URL` does: a space becomes `%20`, as in a path, but a
/// fragment may carry `{`, `}` and `` ` `` unescaped.
fn escape_fragment(fragment: &str) -> String {
    let mut out = String::with_capacity(fragment.len());
    for character in fragment.chars() {
        match character {
            ' ' => out.push_str("%20"),
            '"' => out.push_str("%22"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("%{:02X}", character as u32));
            }
            character => out.push(character),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://json-schema.invalid/root.json";

    #[test]
    fn resolves_relative_references() {
        assert_eq!(
            resolve("defs/n.json", "https://example.com/root.json"),
            Some("https://example.com/defs/n.json".to_string())
        );
        assert_eq!(
            resolve("Tree", BASE),
            Some("https://json-schema.invalid/Tree".to_string())
        );
        assert_eq!(resolve("#/a", BASE), Some(format!("{BASE}#/a")));
        assert_eq!(
            resolve("../c.json", "https://example.com/a/b/d.json"),
            Some("https://example.com/a/c.json".to_string())
        );
        assert_eq!(
            resolve("//other/x", "https://example.com/y/z"),
            Some("https://other/x".to_string())
        );
        assert_eq!(
            resolve("", "https://example.com/a%20b.json"),
            Some("https://example.com/a%20b.json".to_string())
        );
        assert_eq!(
            resolve("#/a b", "https://example.com/x.json"),
            Some("https://example.com/x.json#/a%20b".to_string())
        );
        assert_eq!(
            resolve("schemas/tool.json", BASE),
            Some("https://json-schema.invalid/schemas/tool.json".to_string())
        );
        assert_eq!(
            resolve("http://localhost:1234/integer.json", BASE),
            Some("http://localhost:1234/integer.json".to_string())
        );
    }

    #[test]
    fn an_opaque_base_falls_back_to_the_reference() {
        assert_eq!(resolve("#/a", "urn:example:foo"), None);
    }

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(decode_uri_component("a%20b"), "a b");
        assert_eq!(decode_uri_component("a~1b"), "a~1b");
        assert_eq!(decode_uri_component("%zz"), "%zz");
        assert_eq!(decode_uri_component("50%"), "50%");
    }
}
