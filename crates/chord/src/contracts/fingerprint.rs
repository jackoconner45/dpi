// Fingerprints: the normal form of a contract version and its portable 64-bit hash.
//
// Design §27: "The fingerprint is a hash (`hash64`, portable, not a security boundary) of a
// schema-aware, data-only normal form". It covers params and members, which of them are grantable and the
// flag names; not the host address, not a flag's label, not the name or the version.
//
// Two details decide the hash and both are the original's:
//
// * The text hashed is `JSON.stringify({ normalFormVersion, value })`: keys in *that* order, no spaces.
// * `hash64` runs two FNV-1a lanes over the UTF-8 bytes with 32-bit wrapping multiplication (`Math.imul`),
//   the low lane from `0x811c9dc5` with prime `0x01000193`, the high one from `0xcbf29ce4` with prime
//   `0x01000197`, and writes the high lane's eight hex digits, then the low lane's.
//
// Members are a sorted dictionary per kind. Event members are a node of their own, and keyed and
// `queries` members too, so a contract without them keeps the fingerprint it had before those kinds
// existed.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::contract::{MemberKindTag, MembersData, VersionData};
use crate::contracts::history::Change;
use crate::contracts::params::ParamsData;
use crate::data::js::compare_strings;

/// Version of the normal form. A change to the normal form changes it, and is a link-protocol change.
///
/// It stays 2 although a remote contract's node changed in slice 15 (members, grantable ones and
/// flags instead of variants): documents' stored fingerprints carry it, and a remote node of another
/// shape changes the remote fingerprints by itself.
pub const NORMAL_FORM_VERSION: u32 = 2;

/// The kind of contract a version belongs to, as the normal form writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContractKind {
    /// Reachable only on its own host; identity is (type, params).
    Local,
    /// Reachable across links; identity is (type, params, principal key).
    Remote,
}

impl ContractKind {
    /// The kind as the normal form writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            ContractKind::Local => "local",
            ContractKind::Remote => "remote",
        }
    }
}

/// Materializes a version with its fingerprint.
///
/// The normal form is `{ kind: "local", params, members }` or `{ kind: "remote", params, members,
/// grantable, flags }`, with the grantable members and the flag names sorted and a flag's label left out.
pub fn materialize(
    kind: ContractKind,
    params: &ParamsData,
    version: u32,
    members: MembersData,
    grantable: &[String],
    flags: &[String],
    changes: Vec<Change>,
) -> VersionData {
    let mut grantable_names = grantable.to_vec();
    grantable_names.sort_by(|left, right| compare_strings(left, right));
    let mut flag_names = flags.to_vec();
    flag_names.sort_by(|left, right| compare_strings(left, right));
    let members_normal = members_normal(&members);
    let normal = match kind {
        ContractKind::Local => JsonValue::object([
            (Rc::from("kind"), JsonValue::string(kind.as_str())),
            (Rc::from("params"), params.normal.clone()),
            (Rc::from("members"), members_normal),
        ]),
        ContractKind::Remote => JsonValue::object([
            (Rc::from("kind"), JsonValue::string(kind.as_str())),
            (Rc::from("params"), params.normal.clone()),
            (Rc::from("members"), members_normal),
            (
                Rc::from("grantable"),
                JsonValue::array(
                    grantable_names
                        .iter()
                        .map(|name| JsonValue::string(name.as_str())),
                ),
            ),
            (
                Rc::from("flags"),
                JsonValue::array(
                    flag_names
                        .iter()
                        .map(|name| JsonValue::string(name.as_str())),
                ),
            ),
        ]),
    };
    let mut grants: Vec<String> = grantable_names;
    grants.extend(flag_names);
    grants.sort_by(|left, right| compare_strings(left, right));
    VersionData {
        version,
        fingerprint: fingerprint_of(&normal),
        members,
        grantable: grantable.to_vec(),
        grants,
        normal,
        changes,
    }
}

/// `hash64` of `JSON.stringify({ normalFormVersion, value: normal })`: the fingerprint of a normal form.
pub fn fingerprint_of(normal: &JsonValue) -> String {
    let text = dpi_schema::json::stringify(&JsonValue::object([
        (
            Rc::from("normalFormVersion"),
            JsonValue::number(NORMAL_FORM_VERSION as f64),
        ),
        (Rc::from("value"), normal.clone()),
    ]));
    hash64(&text)
}

/// Members as a sorted dictionary of `{ state }`, `{ args, result }`, `{ keyed }` (`{ keyed, key }` for a
/// host-keyed member), `{ event }` or `{ queries, args }`.
fn members_normal(members: &MembersData) -> JsonValue {
    let mut entries: Vec<(String, JsonValue)> = Vec::new();
    for (member, queries) in members.queries.iter() {
        let args: Vec<(Rc<str>, JsonValue)> = queries
            .args
            .iter()
            .map(|(query, schema)| (Rc::from(query), schema.normal.clone()))
            .collect();
        entries.push((
            member.to_string(),
            JsonValue::object([
                (Rc::from("queries"), queries.item.normal.clone()),
                (Rc::from("args"), JsonValue::object(sorted(args))),
            ]),
        ));
    }
    for (member, schema) in members.state.iter() {
        entries.push((
            member.to_string(),
            JsonValue::object([(Rc::from("state"), schema.normal.clone())]),
        ));
    }
    for (member, schema) in members.events.iter() {
        entries.push((
            member.to_string(),
            JsonValue::object([(Rc::from("event"), schema.normal.clone())]),
        ));
    }
    for (member, keyed) in members.keyed.iter() {
        let node = match &keyed.key {
            None => JsonValue::object([(Rc::from("keyed"), keyed.schema.normal.clone())]),
            Some(kind) => JsonValue::object([
                (Rc::from("keyed"), keyed.schema.normal.clone()),
                (Rc::from("key"), JsonValue::string(kind.kind.as_str())),
            ]),
        };
        entries.push((member.to_string(), node));
    }
    for (member, method) in members.methods.iter() {
        entries.push((
            member.to_string(),
            JsonValue::object([
                (Rc::from("args"), method.args.normal.clone()),
                (Rc::from("result"), method.result.normal.clone()),
            ]),
        ));
    }
    entries.sort_by(|(left, _), (right, _)| compare_strings(left, right));
    JsonValue::object(sorted(
        entries
            .into_iter()
            .map(|(key, value)| (Rc::from(key), value))
            .collect(),
    ))
}

/// Sorts entries by key as JavaScript's `<` sorts them, for the dictionaries the normal form builds.
fn sorted(mut entries: Vec<(Rc<str>, JsonValue)>) -> Vec<(Rc<str>, JsonValue)> {
    entries.sort_by(|(left, _), (right, _)| compare_strings(left, right));
    entries
}

/// 16 hex characters from two 32-bit FNV-1a lanes (different offset bases and primes) over the UTF-8
/// bytes.
pub fn hash64(text: &str) -> String {
    let mut low: u32 = 0x811c_9dc5;
    let mut high: u32 = 0xcbf2_9ce4;
    for byte in text.as_bytes() {
        low = (low ^ u32::from(*byte)).wrapping_mul(0x0100_0193);
        high = (high ^ u32::from(*byte)).wrapping_mul(0x0100_0197);
    }
    format!("{high:08x}{low:08x}")
}

/// The member kind a name has, as `MemberKindTag` writes it: for the one-kind rule across a history.
pub fn member_kind_tag(tag: MemberKindTag) -> &'static str {
    match tag {
        MemberKindTag::State => "state",
        MemberKindTag::Method => "method",
        MemberKindTag::Keyed => "keyed",
        MemberKindTag::Event => "event",
        MemberKindTag::Queries => "queries",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash64_is_the_originals_two_lanes() {
        // Pinned from the original (`tools/suites/chord_fingerprint.mjs`): the empty text is both offset
        // bases, and `abc` is each lane's FNV-1a over three bytes.
        assert_eq!(hash64(""), "cbf29ce4811c9dc5");
        assert_eq!(hash64("abc"), "83b0d2fc1a47e90b");
        assert_eq!(hash64("abc").len(), 16);
    }

    #[test]
    fn the_fingerprint_hashes_the_wrapped_normal_form() {
        let normal = JsonValue::object([(Rc::from("kind"), JsonValue::string("local"))]);
        let expected = hash64(r#"{"normalFormVersion":2,"value":{"kind":"local"}}"#);
        assert_eq!(fingerprint_of(&normal), expected);
    }
}
