// The `dpi-ai` view an extension imports, minus the half this crate does not have.
//
// `core/extensions/dpi-ai-extension-view.ts` is the module every extension is handed as
// `@earendil-works/pi-ai`: dpi-ai's compat entry point (`export * from "@earendil-works/pi-ai/compat"`),
// re-exported TypeBox types, and one function of its own - `StringEnum`.
//
// The compat entry point is dpi-ai's old global API: `stream()`/`complete()` dispatch, the API
// registry, generated catalog reads and image generation. None of it is ported (that is the
// `AiDispatch` set in [`crate::EXCLUDED`]), so a Rust extension does not receive it from here. What
// is ported is `StringEnum`, which is the coding agent's own code and has no dependency on the
// facade.
//
// ## Why the schema is JSON and not a [`crate::typebox::Schema`]
//
// `StringEnum` builds its schema with `Type.Unsafe<T>({...})`: TypeBox carries an unchecked object
// through, and the result is a *value*, not something the builders compose. The accepted members
// are runtime strings, which [`crate::typebox::Schema::Enum`] deliberately cannot hold (it takes
// `&'static str`, because the settings artifact is compared byte for byte). So the answer here is
// the JSON object `Type.Unsafe` would have wrapped, and a caller that needs it in a schema states it
// as `Schema::Unknown` with the object alongside - the same unchecked status the original gives it.
//
// The two optional members are spread by `options?.description && {...}`, so an empty string is
// omitted rather than written: that is JavaScript's falsy test, not a presence test, and it is the
// one detail a naive port gets wrong.

use dpi_ai_core::{JsonObject, JsonValue};

/// The optional members of [`string_enum`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StringEnumOptions<'a> {
    /// `description`: the tooltip and the artifact's `description`. An empty string is omitted.
    pub description: Option<&'a str>,
    /// `default`: the value a reader may assume. An empty string is omitted.
    pub default: Option<&'a str>,
}

/// `StringEnum(values, options)`: `{ type: "string", enum: [...] }` with the optional members.
///
/// The shape is what Google's API and the providers that reject `anyOf`/`const` need: a plain string
/// with an `enum`, not one branch per value. Members keep the order they were given in.
#[must_use]
pub fn string_enum(values: &[&str], options: StringEnumOptions<'_>) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("type", "string");
    object.insert(
        "enum",
        JsonValue::Array(
            values
                .iter()
                .map(|value| JsonValue::String((*value).to_owned()))
                .collect(),
        ),
    );
    // `options?.description && {...}`: an empty string is falsy in JavaScript, so it is left out.
    if let Some(description) = options.description.filter(|text| !text.is_empty()) {
        object.insert("description", description);
    }
    if let Some(default) = options.default.filter(|text| !text.is_empty()) {
        object.insert("default", default);
    }
    JsonValue::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(value: &JsonValue) -> String {
        value.to_json_text()
    }

    #[test]
    fn the_members_are_the_string_type_and_the_values() {
        assert_eq!(
            json(&string_enum(&["a", "b"], StringEnumOptions::default())),
            r#"{"type":"string","enum":["a","b"]}"#
        );
    }

    #[test]
    fn the_optionals_follow_in_description_then_default_order() {
        let schema = string_enum(
            &["x", "y"],
            StringEnumOptions {
                description: Some("pick"),
                default: Some("y"),
            },
        );
        assert_eq!(
            json(&schema),
            r#"{"type":"string","enum":["x","y"],"description":"pick","default":"y"}"#
        );
    }

    #[test]
    fn an_empty_optional_is_omitted() {
        let schema = string_enum(
            &["x"],
            StringEnumOptions {
                description: Some(""),
                default: Some(""),
            },
        );
        assert_eq!(json(&schema), r#"{"type":"string","enum":["x"]}"#);
    }

    #[test]
    fn an_empty_enum_is_still_a_schema() {
        assert_eq!(
            json(&string_enum(&[], StringEnumOptions::default())),
            r#"{"type":"string","enum":[]}"#
        );
    }
}
