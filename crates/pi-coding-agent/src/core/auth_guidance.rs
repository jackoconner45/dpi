// The three messages a user sees when no model is usable: no models, no selection, no key.
//
// `core/auth-guidance.ts`. Each message embeds the same login help, which points at the two docs
// files (`providers.md`, `models.md`) under the package's docs directory. The docs directory is a
// parameter because [`crate::config::get_docs_path`] already takes one: the crate does not know where
// it was installed, and `docs/PLAN.md` keeps that out of the library.

/// The provider id that stands for "whatever the selected model is", so the message can name it.
const UNKNOWN_PROVIDER: &str = "unknown";

/// `getProviderLoginHelp`: how to log in, and the two docs that explain it.
#[must_use]
pub fn get_provider_login_help(docs_dir: &str) -> String {
    [
        "Use /login to log into a provider via OAuth or API key. See:".to_owned(),
        format!("  {}/providers.md", docs_dir.trim_end_matches('/')),
        format!("  {}/models.md", docs_dir.trim_end_matches('/')),
    ]
    .join("\n")
}

/// `formatNoModelsAvailableMessage`.
#[must_use]
pub fn format_no_models_available_message(docs_dir: &str) -> String {
    format!("No models available. {}", get_provider_login_help(docs_dir))
}

/// `formatNoModelSelectedMessage`.
#[must_use]
pub fn format_no_model_selected_message(docs_dir: &str) -> String {
    format!(
        "No model selected.\n\n{}\n\nThen use /model to select a model.",
        get_provider_login_help(docs_dir)
    )
}

/// `formatNoApiKeyFoundMessage`: `provider`'s missing key, or the selected model's.
#[must_use]
pub fn format_no_api_key_found_message(docs_dir: &str, provider: &str) -> String {
    // `unknown` is the placeholder a caller passes when it only knows there is a selected model, so
    // the message must not say "for unknown".
    let provider_display = if provider == UNKNOWN_PROVIDER {
        "the selected model"
    } else {
        provider
    };
    format!(
        "No API key found for {provider_display}.\n\n{}",
        get_provider_login_help(docs_dir)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_help_names_both_docs() {
        let help = get_provider_login_help("/pkg/docs");
        assert!(help.contains("/pkg/docs/providers.md"));
        assert!(help.contains("/pkg/docs/models.md"));
    }

    #[test]
    fn an_unknown_provider_names_the_selected_model() {
        let message = format_no_api_key_found_message("/pkg/docs", "unknown");
        assert!(message.starts_with("No API key found for the selected model."));
    }

    #[test]
    fn a_named_provider_names_itself() {
        let message = format_no_api_key_found_message("/pkg/docs", "openrouter");
        assert!(message.starts_with("No API key found for openrouter."));
    }

    #[test]
    fn the_no_model_message_says_what_to_do_next() {
        let message = format_no_model_selected_message("/pkg/docs");
        assert!(message.starts_with("No model selected.\n\n"));
        assert!(message.ends_with("Then use /model to select a model."));
    }
}
