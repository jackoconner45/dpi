// The format checks of JSON Schema 2020-12, for `compile`'s format table.
//
// An optional part of the package: without a table, `format` is an annotation, which is what draft
// 2020-12 says it is by default. The original ships these behind a separate entry point
// (`@earendil-works/pi-schema/formats`) so a schema that does not check formats does not carry them;
// here they are behind the `formats` feature for the same reason.
//
// The checks are adapted from TypeBox 1.3.27 (MIT, (c) Haydn Paterson), which is what the original
// ports, so an answer agrees with the original's rather than with some other reading of the RFCs. Where
// TypeBox uses a regular expression with constructs this crate's engine does not implement (a
// backreference inside a lookbehind, a nested property escape), it is hand-written and says so.

use std::collections::HashMap;
use std::sync::OnceLock;

mod date;
mod hostname;
mod idna;
mod net;

/// A format check: whether `value` (a string) has the format.
pub type FormatCheck = fn(&str) -> bool;

/// The format checks, by name.
///
/// `Formats::all()` is every format 2020-12 defines, plus `url` and `json-pointer-uri-fragment`, which
/// TypeBox and ajv-formats also check. Pass a subset to check fewer, or add a custom one.
pub struct Formats {
    checks: HashMap<String, FormatCheck>,
}

impl Formats {
    /// An empty table, the checks added by [`Formats::insert`].
    pub fn new() -> Formats {
        Formats {
            checks: HashMap::new(),
        }
    }

    /// Every format the package checks.
    pub fn all() -> &'static Formats {
        static ALL: OnceLock<Formats> = OnceLock::new();
        ALL.get_or_init(|| {
            let mut formats = Formats::new();
            for (name, check) in [
                ("date", date::is_date as FormatCheck),
                ("date-time", date::is_date_time),
                ("duration", date::is_duration),
                ("email", hostname::is_email),
                ("hostname", hostname::is_hostname),
                ("idn-email", idna::is_idn_email),
                ("idn-hostname", idna::is_idn_hostname),
                ("ipv4", net::is_ipv4),
                ("ipv6", net::is_ipv6),
                ("iri", net::is_iri),
                ("iri-reference", net::is_iri_reference),
                ("json-pointer", net::is_json_pointer),
                (
                    "json-pointer-uri-fragment",
                    net::is_json_pointer_uri_fragment,
                ),
                ("regex", net::is_regex),
                ("relative-json-pointer", net::is_relative_json_pointer),
                ("time", date::is_time),
                ("uri", net::is_uri),
                ("uri-reference", net::is_uri_reference),
                ("uri-template", net::is_uri_template),
                ("url", net::is_url),
                ("uuid", net::is_uuid),
            ] {
                formats.insert(name, check);
            }
            formats
        })
    }

    /// Adds or replaces a format.
    pub fn insert(&mut self, name: impl Into<String>, check: FormatCheck) -> &mut Formats {
        self.checks.insert(name.into(), check);
        self
    }

    /// The check of `name`, if the table has it.
    pub fn get(&self, name: &str) -> Option<FormatCheck> {
        self.checks.get(name).copied()
    }

    /// The format names the table checks.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.checks.keys().map(String::as_str)
    }
}

impl Clone for Formats {
    fn clone(&self) -> Formats {
        Formats {
            checks: self.checks.clone(),
        }
    }
}

impl Default for Formats {
    fn default() -> Self {
        Formats::new()
    }
}

/// Runs one format check by name, for tests and for a caller that has a name and a value.
pub fn check(name: &str, value: &str) -> Option<bool> {
    Formats::all().get(name).map(|check| check(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_2020_12_format_is_present() {
        let formats = Formats::all();
        for name in [
            "date",
            "date-time",
            "duration",
            "email",
            "hostname",
            "idn-email",
            "idn-hostname",
            "ipv4",
            "ipv6",
            "iri",
            "iri-reference",
            "json-pointer",
            "regex",
            "relative-json-pointer",
            "time",
            "uri",
            "uri-reference",
            "uri-template",
            "uuid",
        ] {
            assert!(formats.get(name).is_some(), "{name} missing");
        }
        assert!(formats.get("url").is_some());
        assert!(formats.get("json-pointer-uri-fragment").is_some());
        assert!(formats.get("unknown").is_none());
    }
}
