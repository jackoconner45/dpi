// How a request identifies the calling app: `ClientIdentity` and its attribution.
//
// `utils/identity.ts` maps these to provider headers. Only the data is ported: the header-formatting
// functions are request behaviour and belong to whichever crate builds requests. `ClientIdentity`
// is explicitly plain JSON in the original ("so it can be persisted"), which is why every member is
// optional and `attribution: null` is distinct from `attribution` being absent: `null` turns off
// attribution set by a merged identity, and absent inherits it.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;

/// How the `User-Agent` is built.
///
/// `"short"` sends `dpi`; `"detailed"` (the default) sends the full product/runtime string;
/// `{ custom }` sends the given value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserAgentMode {
    /// `"short"` or `"detailed"`.
    Named(UserAgentPreset),
    /// An explicit `User-Agent`.
    Custom {
        /// The value to send.
        custom: String,
    },
}

/// The preset `User-Agent` modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserAgentPreset {
    /// `details` omitted: just `dpi`.
    Short,
    /// The full product, platform and runtime string.
    Detailed,
}

impl Default for UserAgentMode {
    fn default() -> Self {
        Self::Named(UserAgentPreset::Detailed)
    }
}

/// Who requests are attributed to, `ClientAttribution`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientAttribution {
    /// App name.
    pub name: String,
    /// App URL.
    pub url: String,
    /// App categories, e.g. `["cli-agent"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<String>>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// How dpi-ai identifies the app to providers.
///
/// Every member is optional and absent members use dpi-ai's defaults. `attribution` is
/// `ClientAttribution | null` and *optional*: three states, so it is an `Option<Option<_>>` whose
/// serialisation writes `null` for the inner one, matching `"attribution": null` on the wire.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientIdentity {
    /// The `User-Agent` style. Default: [`UserAgentMode::default`] (`detailed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<UserAgentMode>,
    /// Provider attribution headers. Absent inherits; `null` turns attribution off.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub attribution: Option<Option<ClientAttribution>>,
    /// The version in the detailed `User-Agent`. Default: dpi-ai's version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `Option<Option<T>>` support: absent stays absent, `null` stays `null`, a value stays a value.
///
/// Shared with `model::ThinkingLevelMap`, whose members have the same three states.
pub(crate) mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer, T: Serialize>(
        value: &Option<Option<T>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(inner) => inner.serialize(serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Option<Option<T>>, D::Error> {
        // Any present value, including `null`, is `Some`; the outer `Option` is only the guard the
        // attribute needs to make the field optional.
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_attribution_stays_absent() {
        let identity: ClientIdentity = serde_json::from_str(r#"{"version":"1.2.3"}"#).unwrap();
        assert_eq!(identity.attribution, None);
        assert_eq!(
            serde_json::to_string(&identity).unwrap(),
            r#"{"version":"1.2.3"}"#
        );
    }

    #[test]
    fn null_attribution_is_preserved() {
        let identity: ClientIdentity = serde_json::from_str(r#"{"attribution":null}"#).unwrap();
        assert_eq!(identity.attribution, Some(None));
        assert_eq!(
            serde_json::to_string(&identity).unwrap(),
            r#"{"attribution":null}"#
        );
    }

    #[test]
    fn user_agent_modes_round_trip() {
        let short: UserAgentMode = serde_json::from_str("\"short\"").unwrap();
        assert_eq!(short, UserAgentMode::Named(UserAgentPreset::Short));
        let custom: UserAgentMode = serde_json::from_str(r#"{"custom":"my-app/1"}"#).unwrap();
        assert_eq!(
            custom,
            UserAgentMode::Custom {
                custom: "my-app/1".to_string()
            }
        );
        assert_eq!(
            serde_json::to_string(&custom).unwrap(),
            r#"{"custom":"my-app/1"}"#
        );
    }
}
