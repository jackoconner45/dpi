// The OpenAI prompt-cache key limit: `api/openai-prompt-cache.ts`.
//
// Every OpenAI-family adapter sends `prompt_cache_key` from the caller's session id, and the API
// rejects one longer than 64 code points. `Array.from(key)` splits by *code point*, so a key of
// emoji is measured in characters, not UTF-16 units or bytes; the port's `chars()` is the same
// unit, except where a JavaScript string can hold a lone surrogate, which a Rust string cannot.

/// `OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH`: the longest key the API accepts.
pub const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

/// `clampOpenAIPromptCacheKey`: the key unchanged when it fits, else its first 64 code points.
///
/// `None` stays `None`: an absent key is not the same as an empty one, and only an absent key
/// leaves the `prompt_cache_key` member out of the body.
#[must_use]
pub fn clamp_openai_prompt_cache_key(key: Option<&str>) -> Option<String> {
    let key = key?;
    if key.chars().count() <= OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH {
        return Some(key.to_string());
    }
    Some(
        key.chars()
            .take(OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_key_stays_absent() {
        assert_eq!(clamp_openai_prompt_cache_key(None), None);
        assert_eq!(clamp_openai_prompt_cache_key(Some("")), Some(String::new()));
    }

    #[test]
    fn a_key_that_fits_is_returned_unchanged() {
        let key = "s".repeat(OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH);
        assert_eq!(clamp_openai_prompt_cache_key(Some(&key)), Some(key));
    }

    #[test]
    fn a_longer_key_is_cut_at_64_code_points() {
        let key = format!("{}-tail", "s".repeat(70));
        let clamped = clamp_openai_prompt_cache_key(Some(&key)).expect("a key");
        assert_eq!(clamped, "s".repeat(64));
    }

    /// Code points, not bytes: 65 emoji are 65 characters and 260 bytes.
    #[test]
    fn the_limit_counts_code_points() {
        let key = "🙂".repeat(65);
        let clamped = clamp_openai_prompt_cache_key(Some(&key)).expect("a key");
        assert_eq!(clamped.chars().count(), 64);
        assert_eq!(clamped, "🙂".repeat(64));
        assert_eq!(key.chars().count(), 65);
    }
}
