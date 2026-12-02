// The thinking level a new session starts at, and the levels a user may cycle through.
//
// `core/defaults.ts` is two constants. The level type comes from `@earendil-works/pi-agent-core`,
// whose `ThinkingLevel` is the seven-member set including `off` - the same members as `dpi-ai`'s
// `ModelThinkingLevel`. `dpi-ai-core`'s `ThinkingLevel` is the six-level request type (a request is
// either off or a level), so the seven-member enum is the one these constants use.

use dpi_ai_core::ModelThinkingLevel;

/// `DEFAULT_THINKING_LEVEL`: what a new session reasons at.
pub const DEFAULT_THINKING_LEVEL: ModelThinkingLevel = ModelThinkingLevel::Medium;

/// `THINKING_LEVEL_OPTIONS`, in the order the selector offers them.
pub const THINKING_LEVEL_OPTIONS: [ModelThinkingLevel; 7] = [
    ModelThinkingLevel::Off,
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_one_of_the_offered_levels() {
        assert!(THINKING_LEVEL_OPTIONS.contains(&DEFAULT_THINKING_LEVEL));
        assert_eq!(DEFAULT_THINKING_LEVEL, ModelThinkingLevel::Medium);
    }

    #[test]
    fn the_levels_are_in_the_original_order() {
        let names: Vec<String> = THINKING_LEVEL_OPTIONS
            .iter()
            .map(|level| serde_json::to_value(level).expect("a level serialises"))
            .map(|value| value.as_str().expect("a level is a string").to_owned())
            .collect();
        assert_eq!(
            names,
            ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
    }
}
