// The theme token table: every color a theme file may state, and what each one is for.
//
// `modes/interactive/theme/theme-tokens.ts` is a single table plus the check
// `defineThemeTokens` runs on it at module load. Order is part of the contract: theme files, the
// published `theme.schema.json`, and the resolution pass in `theme.ts` all walk these tokens in this
// order, so a missing or reordered token is a different document rather than a style question.
//
// ## What is a table and what is a type
//
// The original's `ThemeToken`, `ThemeColor`, `ThemeBg`, `OptionalToken`, `RequiredToken`,
// `ThemeColorValues` and `ResolvedThemeColorValues` are type-level projections of the table: erased
// at runtime, derived by the compiler. Rust has no counterpart for a projection over an array
// *value*, so the port keeps the table and answers the three questions those types exist to answer -
// [`REQUIRED_TOKENS`] (a theme file must state it), [`FOREGROUND_TOKENS`] and [`BACKGROUND_TOKENS`]
// (which color slot a value is written into) - as functions over it. Every one is derived from
// [`THEME_TOKENS`], so there is one definition and the oracle compares all four against the
// TypeScript table read independently.
//
// ## The check
//
// `defineThemeTokens` refuses a fallback that names no token, and one in a different color slot.
// Both are ported as [`define_theme_tokens`] with the original's message text, because that text is
// what a theme author reads; [`THEME_TOKENS`] is then the table the check accepts, which is a unit
// test rather than a runtime cost.

/// The color slot a token's value is written into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeSlot {
    /// A text color.
    Foreground,
    /// A background color.
    Background,
}

impl ThemeSlot {
    /// The wire spelling, which is also the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ThemeSlot::Foreground => "foreground",
            ThemeSlot::Background => "background",
        }
    }
}

/// One token: its slot, its description, and the token it falls back to when a theme omits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeTokenDescriptor {
    /// Which color slot the value is written into.
    pub slot: ThemeSlot,
    /// The tooltip and the `description` in the published schema.
    pub description: &'static str,
    /// The token whose value stands in when a theme omits this one, or `None` when the theme must
    /// state it.
    pub fallback: Option<&'static str>,
}

/// Why [`define_theme_tokens`] rejected a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeTokenError {
    /// The fallback names no token in the table.
    UnknownFallback {
        /// The token the descriptor belongs to.
        name: String,
        /// The name it falls back to.
        fallback: String,
    },
    /// The fallback names a token in the other color slot.
    SlotMismatch {
        /// The token the descriptor belongs to.
        name: String,
        /// The name it falls back to.
        fallback: String,
    },
}

impl ThemeTokenError {
    /// The message the original throws, which is what a theme author reads.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            ThemeTokenError::UnknownFallback { name, fallback } => {
                format!("Theme token {name} has unknown fallback {fallback}")
            }
            ThemeTokenError::SlotMismatch { name, fallback } => {
                format!("Theme token {name} has fallback {fallback} in a different color slot")
            }
        }
    }
}

impl std::fmt::Display for ThemeTokenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for ThemeTokenError {}

/// Theme token metadata in the same order theme files and the published JSON Schema use.
pub const THEME_TOKENS: &[(&str, ThemeTokenDescriptor)] = &[
    (
        "accent",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Primary accent color (logo, selected items, cursor)",
            fallback: None,
        },
    ),
    (
        "border",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Normal borders",
            fallback: None,
        },
    ),
    (
        "borderAccent",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Highlighted borders",
            fallback: None,
        },
    ),
    (
        "borderMuted",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Subtle borders",
            fallback: None,
        },
    ),
    (
        "success",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Success states",
            fallback: None,
        },
    ),
    (
        "error",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Error states",
            fallback: None,
        },
    ),
    (
        "warning",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Warning states",
            fallback: None,
        },
    ),
    (
        "muted",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Secondary/dimmed text",
            fallback: None,
        },
    ),
    (
        "dim",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Very dimmed text (more subtle than muted)",
            fallback: None,
        },
    ),
    (
        "text",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Default text color (usually empty string)",
            fallback: None,
        },
    ),
    (
        "thinkingText",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking block text color",
            fallback: None,
        },
    ),
    (
        "scrollbarTrack",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Fullscreen scrollbar track foreground (falls back to muted when omitted)",
            fallback: Some("muted"),
        },
    ),
    (
        "scrollbarThumb",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Fullscreen scrollbar thumb foreground (falls back to text when omitted)",
            fallback: Some("text"),
        },
    ),
    (
        "selectedBg",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Background,
            description: "Selected item background",
            fallback: None,
        },
    ),
    (
        "searchMatchBg",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Background,
            description: "Transcript search match background and current-match text (falls back to \
                selectedBg when omitted)",
            fallback: Some("selectedBg"),
        },
    ),
    (
        "searchMatchText",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Transcript search match text and current-match background (falls back to \
                text when omitted)",
            fallback: Some("text"),
        },
    ),
    (
        "userMessageBg",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Background,
            description: "User message background",
            fallback: None,
        },
    ),
    (
        "userMessageText",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "User message text color",
            fallback: None,
        },
    ),
    (
        "customMessageBg",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Background,
            description: "Custom message background (hook-injected messages)",
            fallback: None,
        },
    ),
    (
        "customMessageText",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Custom message text color",
            fallback: None,
        },
    ),
    (
        "customMessageLabel",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Custom message type label color",
            fallback: None,
        },
    ),
    (
        "toolPendingBg",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Background,
            description: "Tool execution box (pending state)",
            fallback: None,
        },
    ),
    (
        "toolSuccessBg",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Background,
            description: "Tool execution box (success state)",
            fallback: None,
        },
    ),
    (
        "toolErrorBg",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Background,
            description: "Tool execution box (error state)",
            fallback: None,
        },
    ),
    (
        "toolTitle",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Tool execution box title color",
            fallback: None,
        },
    ),
    (
        "toolOutput",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Tool execution box output text color",
            fallback: None,
        },
    ),
    (
        "mdHeading",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown heading text",
            fallback: None,
        },
    ),
    (
        "mdLink",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown link text",
            fallback: None,
        },
    ),
    (
        "mdLinkUrl",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown link URL",
            fallback: None,
        },
    ),
    (
        "mdCode",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown inline code",
            fallback: None,
        },
    ),
    (
        "mdCodeBlock",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown code block content",
            fallback: None,
        },
    ),
    (
        "mdCodeBlockBorder",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown code block fences",
            fallback: None,
        },
    ),
    (
        "mdQuote",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown blockquote text",
            fallback: None,
        },
    ),
    (
        "mdQuoteBorder",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown blockquote border",
            fallback: None,
        },
    ),
    (
        "mdHr",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown horizontal rule",
            fallback: None,
        },
    ),
    (
        "mdListBullet",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Markdown list bullets/numbers",
            fallback: None,
        },
    ),
    (
        "toolDiffAdded",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Added lines in tool diffs",
            fallback: None,
        },
    ),
    (
        "toolDiffRemoved",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Removed lines in tool diffs",
            fallback: None,
        },
    ),
    (
        "toolDiffContext",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Context lines in tool diffs",
            fallback: None,
        },
    ),
    (
        "syntaxComment",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: comments",
            fallback: None,
        },
    ),
    (
        "syntaxKeyword",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: keywords",
            fallback: None,
        },
    ),
    (
        "syntaxFunction",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: function names",
            fallback: None,
        },
    ),
    (
        "syntaxVariable",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: variable names",
            fallback: None,
        },
    ),
    (
        "syntaxString",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: string literals",
            fallback: None,
        },
    ),
    (
        "syntaxNumber",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: number literals",
            fallback: None,
        },
    ),
    (
        "syntaxType",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: type names",
            fallback: None,
        },
    ),
    (
        "syntaxOperator",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: operators",
            fallback: None,
        },
    ),
    (
        "syntaxPunctuation",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Syntax highlighting: punctuation",
            fallback: None,
        },
    ),
    (
        "thinkingOff",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking level border: off",
            fallback: None,
        },
    ),
    (
        "thinkingMinimal",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking level border: minimal",
            fallback: None,
        },
    ),
    (
        "thinkingLow",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking level border: low",
            fallback: None,
        },
    ),
    (
        "thinkingMedium",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking level border: medium",
            fallback: None,
        },
    ),
    (
        "thinkingHigh",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking level border: high",
            fallback: None,
        },
    ),
    (
        "thinkingXhigh",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking level border: xhigh",
            fallback: None,
        },
    ),
    (
        "thinkingMax",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Thinking level border: max (falls back to thinkingXhigh when omitted)",
            fallback: Some("thinkingXhigh"),
        },
    ),
    (
        "bashMode",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "Editor border color in bash mode",
            fallback: None,
        },
    ),
];

/// The token names in table order, which is the order a theme file states them in.
#[must_use]
pub fn theme_token_names() -> Vec<&'static str> {
    THEME_TOKENS.iter().map(|(name, _)| *name).collect()
}

/// The descriptor for `name`, or `None` when the table has no such token.
#[must_use]
pub fn theme_token(name: &str) -> Option<&'static ThemeTokenDescriptor> {
    THEME_TOKENS
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, descriptor)| descriptor)
}

/// The tokens a theme file must state: every token without a fallback.
#[must_use]
pub fn required_tokens() -> Vec<&'static str> {
    THEME_TOKENS
        .iter()
        .filter(|(_, descriptor)| descriptor.fallback.is_none())
        .map(|(name, _)| *name)
        .collect()
}

/// The tokens a theme file may omit: every token with a fallback.
#[must_use]
pub fn optional_tokens() -> Vec<&'static str> {
    THEME_TOKENS
        .iter()
        .filter(|(_, descriptor)| descriptor.fallback.is_some())
        .map(|(name, _)| *name)
        .collect()
}

/// The names of the tokens written into `slot`, in table order.
#[must_use]
pub fn tokens_in_slot(slot: ThemeSlot) -> Vec<&'static str> {
    THEME_TOKENS
        .iter()
        .filter(|(_, descriptor)| descriptor.slot == slot)
        .map(|(name, _)| *name)
        .collect()
}

/// `defineThemeTokens(tokens)`: the table, or why it is not a table.
///
/// The original takes an object literal and answers it unchanged; this takes the same pairs in the
/// same order, so the two messages are reachable and the caller keeps the order. A table with no
/// fallback outside the table, and no fallback in the other slot, is returned as given.
pub fn define_theme_tokens<'a>(
    tokens: &'a [(&'a str, ThemeTokenDescriptor)],
) -> Result<Vec<(&'a str, ThemeTokenDescriptor)>, ThemeTokenError> {
    for (name, descriptor) in tokens {
        let Some(fallback) = descriptor.fallback else {
            continue;
        };
        // The original looks the fallback up in the table it was given, so a descriptor cannot fall
        // back to a token the author forgot to declare.
        let Some(target) = tokens
            .iter()
            .find(|(candidate, _)| *candidate == fallback)
            .map(|(_, descriptor)| descriptor)
        else {
            return Err(ThemeTokenError::UnknownFallback {
                name: (*name).to_owned(),
                fallback: fallback.to_owned(),
            });
        };
        if target.slot != descriptor.slot {
            return Err(ThemeTokenError::SlotMismatch {
                name: (*name).to_owned(),
                fallback: fallback.to_owned(),
            });
        }
    }
    Ok(tokens.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(
        pairs: &[(&'static str, ThemeTokenDescriptor)],
    ) -> Vec<(&'static str, ThemeTokenDescriptor)> {
        pairs.to_vec()
    }

    fn descriptor(slot: ThemeSlot, fallback: Option<&'static str>) -> ThemeTokenDescriptor {
        ThemeTokenDescriptor {
            slot,
            description: "",
            fallback,
        }
    }

    #[test]
    fn the_table_is_a_table() {
        assert_eq!(
            define_theme_tokens(THEME_TOKENS).expect("the ported table is consistent"),
            THEME_TOKENS.to_vec()
        );
    }

    #[test]
    fn an_unknown_fallback_is_refused_with_the_originals_message() {
        let error = define_theme_tokens(&table(&[(
            "thumb",
            descriptor(ThemeSlot::Foreground, Some("nope")),
        )]))
        .expect_err("the fallback names no token");
        assert_eq!(
            error.message(),
            "Theme token thumb has unknown fallback nope"
        );
    }

    #[test]
    fn a_fallback_in_the_other_slot_is_refused() {
        let error = define_theme_tokens(&table(&[
            ("bg", descriptor(ThemeSlot::Background, None)),
            ("fg", descriptor(ThemeSlot::Foreground, Some("bg"))),
        ]))
        .expect_err("the slots differ");
        assert_eq!(
            error.message(),
            "Theme token fg has fallback bg in a different color slot"
        );
    }

    #[test]
    fn the_partitions_cover_every_token_once() {
        let mut names = required_tokens();
        names.extend(optional_tokens());
        names.sort_unstable();
        let mut all = theme_token_names();
        all.sort_unstable();
        assert_eq!(names, all);

        let mut slots = tokens_in_slot(ThemeSlot::Foreground);
        slots.extend(tokens_in_slot(ThemeSlot::Background));
        slots.sort_unstable();
        assert_eq!(slots, all);
    }

    #[test]
    fn every_fallback_names_a_token_that_exists() {
        for (name, descriptor) in THEME_TOKENS {
            let Some(fallback) = descriptor.fallback else {
                continue;
            };
            assert!(
                theme_token(fallback).is_some(),
                "{name} falls back to {fallback}, which is not a token"
            );
        }
    }
}
