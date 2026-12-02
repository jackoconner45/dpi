// Params and identity: the checked params of a get, their key, and the in-process identity of an object.
//
// Design §5, "Params": params are a flat record of required fields, each `str()`, `int()`, `bool()` or
// `oneOf(...)` of string literals, constraints allowed. They are checked for every caller with one
// compiled closed-object schema, and the identity key is the field values in declared order, each
// escaped, joined with `|`.
//
// `join_key` escapes `\` and `|`, so two different part lists never join to one key. Most keys have
// nothing to escape, and the original joins them without mapping a list; so does this, in one pass.

use crate::context::Context;
use crate::contracts::contract::ContractData;
use crate::contracts::fingerprint::ContractKind;
use crate::contracts::host_kind::address_key;
use crate::contracts::params::ParamsData;
use crate::data::validator::{CheckReason, check};

/// Checks `raw` against the contract's params with one compiled closed-object check (`invalid/params`
/// on failure) and returns the caller's own value with its key: the field values in declared order,
/// each escaped, joined with `|`.
pub fn check_params(
    contract: &ContractData,
    raw: &dpi_schema::Value,
    context: &Context,
) -> Result<(dpi_schema::Value, String), crate::data::errors::ChordError> {
    let params = &contract.params;
    check(
        &params.validator(context),
        raw,
        CheckReason::Params,
        context,
    )?;
    let key = params_key(params, raw);
    Ok((raw.clone(), key))
}

/// The key of a params value, the way `check_params` makes it, without a check.
///
/// A caller that already checked the params (a `hostAddress` receives them checked) does not pay for a
/// second check.
pub fn params_key(params: &ParamsData, raw: &dpi_schema::Value) -> String {
    let parts = params
        .fields
        .iter()
        .map(|field| field_value(raw.get(field)))
        .collect::<Vec<_>>();
    join_key(&parts)
}

/// A field value as `String(value)` writes it: a string as it is, a number and a boolean in their text.
fn field_value(value: Option<&dpi_schema::Value>) -> String {
    match value {
        Some(dpi_schema::Value::String(text)) => (**text).to_string(),
        Some(other) => dpi_schema::jsnum::value_to_string(other),
        // A checked params object has every declared field, so this arm is unreachable from a checked
        // value; an unchecked one reads as an absent field's text, which `String(undefined)` is.
        None => "undefined".to_string(),
    }
}

/// The in-process identity of an object: `name|key|principalKey`, each part escaped.
///
/// A `local` object's identity has no principal part, and a remote one's has its principal's key. The
/// original's signature makes the part a type-level requirement for a remote contract; nothing checks it at
/// runtime, so an omitted principal is an identity without that part, which is what a `local` contract's
/// already is.
pub fn identity_key(contract: &ContractData, key: &str, principal_key: Option<&str>) -> String {
    let mut parts = vec![contract.name.clone(), key.to_string()];
    match (contract.kind, principal_key) {
        (ContractKind::Remote, Some(principal)) => parts.push(principal.to_string()),
        (ContractKind::Remote, None) => {}
        (ContractKind::Local, _) => {}
    }
    join_key(&parts)
}

/// An address from a kind's name and params, as a hold names it or a `hostAddress` returned it: the
/// params checked against the kind's with one compiled closed-object check (`invalid/host_address` on
/// failure), the key computed.
pub fn check_address(
    kind: &str,
    params: &ParamsData,
    raw: &dpi_schema::Value,
    context: &Context,
) -> Result<crate::contracts::host_kind::Address, crate::data::errors::ChordError> {
    check(
        &params.validator(context),
        raw,
        CheckReason::HostAddress,
        context,
    )?;
    Ok(address_key(kind, params, raw))
}

/// Joins key parts with `|`, each escaped (`\` and `|`), so two different part lists never join to
/// one key.
pub fn join_key(parts: &[String]) -> String {
    let needs_escape = parts
        .iter()
        .any(|part| part.contains('\\') || part.contains('|'));
    if !needs_escape {
        return parts.join("|");
    }
    parts
        .iter()
        .map(|part| {
            if part.contains('\\') || part.contains('|') {
                part.replace('\\', "\\\\").replace('|', "\\|")
            } else {
                part.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// The parts of a key `join_key` made, unescaped.
pub fn split_key(key: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut chars = key.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => part.push(chars.next().unwrap_or_default()),
            '|' => {
                parts.push(std::mem::take(&mut part));
            }
            other => part.push(other),
        }
    }
    parts.push(part);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_parts_in_order() {
        assert_eq!(
            join_key(&["notes".to_string(), "S1".to_string(), "owner".to_string()]),
            "notes|S1|owner"
        );
    }

    #[test]
    fn a_part_holding_a_separator_is_escaped_so_keys_stay_apart() {
        let first = join_key(&["a|b".to_string(), "c".to_string()]);
        let second = join_key(&["a".to_string(), "b|c".to_string()]);
        assert_ne!(first, second);
        assert_eq!(first, r"a\|b|c");
        assert_eq!(split_key(&first), vec!["a|b".to_string(), "c".to_string()]);
    }

    #[test]
    fn a_backslash_is_escaped_with_itself() {
        let key = join_key(&[r"a\b".to_string(), "c".to_string()]);
        assert_eq!(key, r"a\\b|c");
        assert_eq!(split_key(&key), vec![r"a\b".to_string(), "c".to_string()]);
    }

    #[test]
    fn an_identity_key_names_the_contract_its_params_and_the_principal() {
        assert_eq!(
            join_key(&["notes".to_string(), "S1".to_string(), "guest".to_string()]),
            "notes|S1|guest"
        );
    }
}
