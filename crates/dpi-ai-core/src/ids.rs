// The open string identifiers: `Api`, `ProviderId`, `ImageApi`, `ClassifierApi`.
//
// `types.ts` declares each as `Known… | (string & {})`: a closed set of names the package knows
// plus any string a custom provider invents. Rust has no such type, so each identifier is a newtype
// over `String` that serialises as a bare string, with the known names kept in a companion enum so
// callers can match a known value without comparing string literals.
//
// Four identifiers share this shape; they are written out rather than generated because the known
// names are the wire contract and a table of them reads better than quoting them into a macro.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Generates the shared newtype plumbing for an open identifier.
///
/// `$known` must provide `as_str`, `from_str` and `ALL`.
macro_rules! open_identifier {
    ($name:ident, $known:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// The identifier as written on the wire.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// The known identifier this names, or `None` for a custom one.
            #[must_use]
            pub fn as_known(&self) -> Option<$known> {
                $known::from_wire(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_string())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<$known> for $name {
            fn from(value: $known) -> Self {
                Self(value.as_str().to_string())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Ok(Self(String::deserialize(deserializer)?))
            }
        }
    };
}

open_identifier!(
    Api,
    KnownApi,
    "The transport an API implementation speaks: `Model.api`, `AssistantMessage.api`.\n\nOpen, because a custom provider may register an API name dpi does not ship."
);

open_identifier!(
    ImageApi,
    KnownImageApi,
    "The transport an image-generation API implementation speaks."
);

open_identifier!(
    ClassifierApi,
    KnownClassifierApi,
    "The transport a classifier API implementation speaks."
);

/// A provider's identifier, `provider` in the original.
///
/// Open for the same reason as [`Api`]: `models.json` may declare any provider, and a provider
/// factory can register one at runtime. [`KnownProvider`] lists the ones the package ships.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProviderId(String);

impl ProviderId {
    /// The identifier as written on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The known provider this names, or `None` for a custom one.
    #[must_use]
    pub fn as_known(&self) -> Option<KnownProvider> {
        KnownProvider::from_wire(&self.0)
    }
}

impl From<&str> for ProviderId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for ProviderId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<KnownProvider> for ProviderId {
    fn from(value: KnownProvider) -> Self {
        Self(value.as_str().to_string())
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Serialize for ProviderId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ProviderId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(String::deserialize(deserializer)?))
    }
}

/// Generates the enumeration of known wire names for one open identifier.
macro_rules! known_names {
    ($name:ident, $doc:literal, { $($variant:ident => $wire:literal),+ $(,)? }) => {
        #[doc = $doc]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $(
                #[doc = concat!("`", $wire, "`")]
                $variant,
            )+
        }

        impl $name {
            /// Every known name, in the order `types.ts` declares them.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The wire name.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $wire),+
                }
            }

            /// The known name for a wire string.
            #[must_use]
            pub fn from_wire(value: &str) -> Option<Self> {
                match value {
                    $($wire => Some($name::$variant),)+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                Self::from_wire(&text)
                    .ok_or_else(|| serde::de::Error::unknown_variant(&text, &[]))
            }
        }
    };
}

known_names!(
    KnownApi,
    "The APIs with a first-party implementation under `src/api/`.",
    {
        OpenAiCompletions => "openai-completions",
        MistralConversations => "mistral-conversations",
        OpenAiResponses => "openai-responses",
        AzureOpenAiResponses => "azure-openai-responses",
        OpenAiCodexResponses => "openai-codex-responses",
        AnthropicMessages => "anthropic-messages",
        BedrockConverseStream => "bedrock-converse-stream",
        GoogleGenerativeAi => "google-generative-ai",
        GoogleVertex => "google-vertex",
        DpiMessages => "pi-messages",
    }
);

known_names!(
    KnownImageApi,
    "The image-generation APIs with a first-party implementation.",
    {
        OpenRouterImages => "openrouter-images",
    }
);

known_names!(
    KnownClassifierApi,
    "The classifier APIs with a first-party implementation.",
    {
        TypesafeSystemOne => "typesafe-system-one",
        CloudflareWorkersAiSystemOne => "cloudflare-workers-ai-system-one",
        LlamaCppClassify => "llama-cpp-classify",
        OpenAiDecisions => "openai-decisions",
        DpiDecision => "pi-decision",
    }
);

known_names!(
    KnownProvider,
    "The providers the package ships models for, in `types.ts` order.",
    {
        AmazonBedrock => "amazon-bedrock",
        AntLing => "ant-ling",
        Anthropic => "anthropic",
        Google => "google",
        GoogleVertex => "google-vertex",
        OpenAi => "openai",
        Azure => "azure",
        OpenAiCodex => "openai-codex",
        Radius => "radius",
        Typesafe => "typesafe",
        Nvidia => "nvidia",
        Deepseek => "deepseek",
        GithubCopilot => "github-copilot",
        Xai => "xai",
        Groq => "groq",
        Cerebras => "cerebras",
        OpenRouter => "openrouter",
        VercelAiGateway => "vercel-ai-gateway",
        Zai => "zai",
        ZaiCodingCn => "zai-coding-cn",
        Mistral => "mistral",
        Minimax => "minimax",
        MinimaxCn => "minimax-cn",
        Moonshotai => "moonshotai",
        MoonshotaiCn => "moonshotai-cn",
        Huggingface => "huggingface",
        Fireworks => "fireworks",
        Together => "together",
        Baseten => "baseten",
        Opencode => "opencode",
        OpencodeGo => "opencode-go",
        KimiCoding => "kimi-coding",
        Meta => "meta",
        CloudflareWorkersAi => "cloudflare-workers-ai",
        CloudflareAiGateway => "cloudflare-ai-gateway",
        QwenTokenPlan => "qwen-token-plan",
        QwenTokenPlanCn => "qwen-token-plan-cn",
        QwenTokenPlanIndividual => "qwen-token-plan-individual",
        QwenTokenPlanIndividualCn => "qwen-token-plan-individual-cn",
        Xiaomi => "xiaomi",
        XiaomiTokenPlanCn => "xiaomi-token-plan-cn",
        XiaomiTokenPlanAms => "xiaomi-token-plan-ams",
        XiaomiTokenPlanSgp => "xiaomi-token-plan-sgp",
    }
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_names_round_trip() {
        for known in KnownProvider::ALL {
            assert_eq!(KnownProvider::from_wire(known.as_str()), Some(*known));
            let id = ProviderId::from(*known);
            assert_eq!(id.as_known(), Some(*known));
            assert_eq!(serde_json::to_string(&id).unwrap(), format!("\"{known}\""));
        }
        for known in KnownApi::ALL {
            assert_eq!(KnownApi::from_wire(known.as_str()), Some(*known));
        }
    }

    #[test]
    fn custom_names_survive_a_round_trip() {
        let api = Api::from("my-custom-api");
        assert_eq!(api.as_known(), None);
        assert_eq!(serde_json::to_string(&api).unwrap(), "\"my-custom-api\"");
        let parsed: Api = serde_json::from_str("\"my-custom-api\"").unwrap();
        assert_eq!(parsed, api);
    }

    #[test]
    fn known_enum_rejects_unknown_names() {
        assert!(serde_json::from_str::<KnownApi>("\"not-an-api\"").is_err());
    }
}
