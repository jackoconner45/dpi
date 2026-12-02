// CLI `pi auth logout <provider>` command, ported from `cli/auth-logout.ts`.

use std::sync::Arc;

use dpi_ai::provider_registry::Provider;
use dpi_tui::transform::replace_control_characters;

use crate::cli::auth_terminal::AuthOutput;
use crate::config::DEFAULT_APP_NAME;
use crate::core::model_runtime::{CredentialOperation, ModelRuntime};
use crate::provider_matching::{ProviderIdentity, find_matching_providers};

struct ProviderRef<'a>(&'a Arc<Provider>);

impl ProviderIdentity for ProviderRef<'_> {
    fn provider_id(&self) -> &str {
        &self.0.id
    }

    fn provider_name(&self) -> &str {
        &self.0.name
    }
}

/// Removes stored credentials for `<provider>` and prints status/errors through `terminal`.
///
/// Returns exit code `0` on success or `1` on usage/storage failure.
pub async fn run_auth_logout(
    args: &[String],
    model_runtime: &ModelRuntime,
    terminal: &dyn AuthOutput,
) -> i32 {
    let usage = format!("{DEFAULT_APP_NAME} auth logout <provider>");
    let Some(provider_ref) = args.first() else {
        terminal.error(&format!("Usage: {usage}"));
        return 1;
    };
    if provider_ref.starts_with('-') || args.len() > 1 {
        terminal.error(&format!("Usage: {usage}"));
        return 1;
    }

    let stored = match model_runtime.list_credentials().await {
        Ok(list) => list,
        Err(err) => {
            terminal.error(&format!("Could not read stored credentials: {err}"));
            return 1;
        }
    };

    let all_providers = model_runtime.get_providers();
    let wrapped: Vec<ProviderRef<'_>> = all_providers.iter().map(ProviderRef).collect();
    let matched_provider = find_matching_providers(&wrapped, provider_ref)
        .first()
        .map(|entry| Arc::clone(entry.0));

    let lookup_id = matched_provider
        .as_ref()
        .map(|p| p.id.as_str())
        .unwrap_or(provider_ref.as_str());
    let credential = stored
        .iter()
        .find(|candidate| candidate.provider_id == lookup_id);

    if matched_provider.is_none() && credential.is_none() {
        terminal.error(&format!(
            "Unknown provider \"{}\".",
            replace_control_characters(provider_ref)
        ));
        let mut stored_ids: Vec<&str> = stored.iter().map(|c| c.provider_id.as_str()).collect();
        stored_ids.sort_unstable();
        let list_text = if stored_ids.is_empty() {
            "none".to_owned()
        } else {
            stored_ids.join(", ")
        };
        terminal.error(&format!("Stored credentials: {list_text}"));
        return 1;
    }

    let provider_name = matched_provider
        .as_ref()
        .map(|p| p.name.as_str())
        .unwrap_or(provider_ref.as_str());

    let Some(cred) = credential else {
        terminal.write(&format!(
            "No stored credentials for {provider_name}. Environment variables and models.json config are unchanged."
        ));
        return 0;
    };

    if let Err(err) = model_runtime
        .commit_credential(&cred.provider_id, CredentialOperation::Logout, None)
        .await
    {
        terminal.error(&format!(
            "Credentials removed for {provider_name}, but local model state could not be synchronized: {}",
            err.message()
        ));
        return 1;
    }

    if cred.kind == "oauth" {
        terminal.write(&format!("Logged out of {provider_name}."));
    } else {
        terminal.write(&format!(
            "Removed stored API key for {provider_name}. Environment variables and models.json config are unchanged."
        ));
    }
    0
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::core::auth_storage::AuthStorage;
    use crate::core::model_runtime::{ModelRuntimeOptions, PassthroughComposer};
    use crate::core::runtime_credentials::RuntimeCredentials;
    use dpi_ai::auth::CredentialStore;

    #[derive(Default)]
    struct CaptureOutput {
        out: Mutex<Vec<String>>,
        err: Mutex<Vec<String>>,
    }

    impl AuthOutput for CaptureOutput {
        fn write(&self, line: &str) {
            self.out.lock().expect("out").push(line.to_owned());
        }
        fn error(&self, line: &str) {
            self.err.lock().expect("err").push(line.to_owned());
        }
    }

    #[tokio::test]
    async fn unknown_provider_returns_non_zero_and_lists_stored() {
        let store: Arc<dyn CredentialStore> = Arc::new(AuthStorage::in_memory(Default::default()));
        let rt = ModelRuntime::build(
            ModelRuntimeOptions {
                credentials: Some(Arc::new(RuntimeCredentials::new(store))),
                ..ModelRuntimeOptions::default()
            },
            "/tmp/agent",
            Vec::new(),
            Arc::new(PassthroughComposer),
        );
        let out = CaptureOutput::default();
        let code = run_auth_logout(&["missing".into()], &rt, &out).await;
        assert_eq!(code, 1);
        let errs = out.err.lock().expect("err");
        assert!(errs[0].contains("Unknown provider"));
        assert!(errs[1].contains("Stored credentials: none"));
    }
}
