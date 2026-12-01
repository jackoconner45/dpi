// Building the text a model selector searches, and deciding whether a model's name says anything new.
//
// `modes/interactive/model-search.ts`. Two functions and one rule:
//
//   * [`get_model_search_text`] and [`get_model_selector_search_text`] build the string a fuzzy
//     matcher sees. They differ in one place: the selector form leaves the bare model id out of the
//     leading position, so `provider` and `provider/id` queries rank above a proxy provider whose id
//     happens to contain the query.
//   * [`get_distinct_model_name`] answers a name only when it has words the id does not, so a renamed
//     override such as "MiniMax M3 [rasmus@openrouter, parasail]" survives while "Claude Sonnet 4.5
//     (EU)" for an id that already says all of that does not.
//
// The word splitting is `/[^\p{L}\p{N}]+/u` - letters and numbers of any script - so it needs Unicode
// character classes rather than `[a-z0-9]`. `char::is_alphanumeric` is that predicate.

/// The fields a search item carries: an id, its provider, and an optional display name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSearchItem {
    /// The model id, e.g. `minimax/minimax-m3`.
    pub id: String,
    /// The provider id, e.g. `openrouter`.
    pub provider: String,
    /// The display name, when the model has one.
    pub name: Option<String>,
}

/// `getModelSearchText`: the text the general model search ranks.
#[must_use]
pub fn get_model_search_text(item: &ModelSearchItem) -> String {
    let name = item
        .name
        .as_deref()
        .map(|name| format!(" {name}"))
        .unwrap_or_default();
    format!(
        "{id} {provider} {provider}/{id} {provider} {id}{name}",
        id = item.id,
        provider = item.provider
    )
}

/// `getModelSelectorSearchText`: the same text with the bare id moved out of the leading position.
#[must_use]
pub fn get_model_selector_search_text(item: &ModelSearchItem) -> String {
    let name = item
        .name
        .as_deref()
        .map(|name| format!(" {name}"))
        .unwrap_or_default();
    format!(
        "{provider} {provider}/{id} {provider} {id}{name}",
        id = item.id,
        provider = item.provider
    )
}

/// `getDistinctModelName`: the name when it has words the id does not.
#[must_use]
pub fn get_distinct_model_name(id: &str, name: Option<&str>) -> Option<String> {
    let name = name.map(str::trim).filter(|name| !name.is_empty())?;
    let id_words = split_model_label(id);
    let compact_id = id_words.concat();
    // A single-character word only counts when the id has it as a whole word: "4" is not covered by
    // "mistral-small-2603", while "m3" is covered by "minimax-m3".
    let is_covered = |word: &str| {
        id_words.iter().any(|existing| existing == word)
            || (word.chars().count() > 1 && compact_id.contains(word))
    };
    if split_model_label(name).iter().all(|word| is_covered(word)) {
        None
    } else {
        Some(name.to_owned())
    }
}

/// `splitModelLabel`: a label's lowercased words, split on everything that is not a letter or number.
///
/// The original splits on `/[^\p{L}\p{N}]+/u`, so both predicates are used: `is_alphabetic` is `\p{L}`
/// and `is_numeric` is `\p{N}`. `is_alphanumeric` would not do, because it excludes `\p{No}` (a
/// superscript, a fraction) where the original keeps it.
fn split_model_label(value: &str) -> Vec<String> {
    value
        .to_lowercase()
        .split(|character: char| !(character.is_alphabetic() || character.is_numeric()))
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, provider: &str, name: Option<&str>) -> ModelSearchItem {
        ModelSearchItem {
            id: id.to_owned(),
            provider: provider.to_owned(),
            name: name.map(str::to_owned),
        }
    }

    #[test]
    fn the_search_text_repeats_the_provider_and_id() {
        let text = get_model_search_text(&item("m/x", "p", None));
        assert_eq!(text, "m/x p p/m/x p m/x");
    }

    #[test]
    fn a_name_is_appended() {
        let text = get_model_search_text(&item("m/x", "p", Some("X Model")));
        assert_eq!(text, "m/x p p/m/x p m/x X Model");
    }

    #[test]
    fn the_selector_text_leaves_the_bare_id_out_of_front() {
        let text = get_model_selector_search_text(&item("m/x", "p", None));
        assert_eq!(text, "p p/m/x p m/x");
    }

    #[test]
    fn a_name_that_only_restates_the_id_is_not_distinct() {
        // Different casing and separators, and a dropped prefix, are the same words.
        assert_eq!(
            get_distinct_model_name(
                "eu.anthropic.claude-sonnet-4-5-v1:0",
                Some("Claude Sonnet 4.5 (EU)")
            ),
            None
        );
        assert_eq!(
            get_distinct_model_name("minimax/minimax-m3", Some("MiniMax M3")),
            None
        );
    }

    #[test]
    fn a_name_with_new_words_is_distinct() {
        assert_eq!(
            get_distinct_model_name(
                "minimax/minimax-m3",
                Some("MiniMax M3 [rasmus@openrouter, parasail]")
            ),
            Some("MiniMax M3 [rasmus@openrouter, parasail]".to_owned())
        );
    }

    #[test]
    fn a_single_digit_word_must_be_a_whole_id_word() {
        // "4" is not a word of the id, so a name carrying it is distinct.
        assert_eq!(
            get_distinct_model_name("mistral-small-2603", Some("Small 4")),
            Some("Small 4".to_owned())
        );
    }

    #[test]
    fn an_absent_or_blank_name_is_not_distinct() {
        assert_eq!(get_distinct_model_name("m/x", None), None);
        assert_eq!(get_distinct_model_name("m/x", Some("   ")), None);
    }
}
