// The `llama.cpp` built-in extension: `extensions/llama/index.ts`'s `llamaExtension` factory.
//
// Registers the llama.cpp provider and the `/llama` manager command. The original drives the
// manager through `dpi-tui` dialogs (`showLlamaUi`, model list, Hugging Face search, progress
// screens); the port's UI side is the state-machine half in `ui.rs` (`LlamaManagerAction`,
// `run_with_progress`), and a command handler cannot mount a TUI component, so `/llama` is a
// text command over the same catalog operations: `list` shows the router's models with their
// load state, `load <id>` unloads-others-then-loads, `unload <id>` unloads, and `download`
// reports the repository form the interactive search would take.
//
// The catalog operations follow the original one for one:
//
// * `syncCatalog`: `client.list`, `provider.setCatalog`, `modelRegistry.refresh` for the
//   llama provider (kept live even in offline mode - `/llama` just contacted the server).
// * `loadModel`: unload-others when loaded models exist, load-and-wait with restore-on-cancel,
//   re-sync, and the `Loaded …` / `Load started for …` notification.
// * `unloadModel`: unload-and-wait, re-sync, `Unloaded …`.
// * `configuredClient`: the registry's provider auth, `LLAMA_BASE_URL` from its env, else the
//   auth base URL, normalized.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use dpi_ai_core::CancelToken;

use dpi_ai::http::HttpClient;

use crate::core::model_registry::ModelRegistry;
use crate::extensions::llama::client::{
    BufferedBody, LlamaClient, LlamaError, LlamaFetch, LlamaMethod, LlamaModelInfo,
    LlamaModelStatus, LlamaRequest, SendFuture, normalize_llama_server_url,
};
use crate::extensions::llama::provider::{
    LLAMA_PROVIDER_ID, LlamaProviderController, create_llama_provider,
};
use crate::extensions::{Extension, ExtensionError, ExtensionReply};

/// The provider id `/login` configures for the router.
pub const LLAMA_LOGIN_HINT: &str = "Configure llama.cpp with /login llama.cpp";

/// An HTTP fetch over dpi-ai's reqwest client, for the llama.cpp router.
pub struct ReqwestLlamaFetch {
    client: dpi_ai::http::ReqwestClient,
}

impl ReqwestLlamaFetch {
    /// A fetch over a default reqwest client.
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: dpi_ai::http::ReqwestClient::new(),
        }
    }
}

impl Default for ReqwestLlamaFetch {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl LlamaFetch for ReqwestLlamaFetch {
    fn send(
        &self,
        request: &LlamaRequest,
        cancel: Option<&CancelToken>,
        timeout: Duration,
    ) -> SendFuture<'_> {
        let client = self.client.clone();
        let url = request.url.clone();
        let method = request.method;
        let headers = request.headers.clone();
        let body = request.body.clone();
        let cancelled = cancel.is_some_and(CancelToken::is_cancelled);
        let cancel_token = cancel.cloned();
        Box::pin(async move {
            if cancelled {
                return Err(LlamaError::Cancelled);
            }
            let mut header_map = dpi_ai_core::json::OrderedMap::new();
            for (name, value) in &headers {
                header_map.insert(name.clone(), value.clone());
            }
            let http_request = dpi_ai::http::HttpRequest {
                url,
                method: match method {
                    LlamaMethod::Get => "GET".to_owned(),
                    LlamaMethod::Post => "POST".to_owned(),
                },
                headers: header_map,
                body: body.unwrap_or_default(),
                body_bytes: None,
                timeout: Some(timeout),
                cancel: cancel_token,
            };
            let request_url = http_request.url.clone();
            let response = client
                .send(http_request)
                .await
                .map_err(|error| match error {
                    dpi_ai::http::HttpError::Aborted => LlamaError::Cancelled,
                    other => LlamaError::Unreachable {
                        server_url: request_url.clone(),
                        detail: other.to_string(),
                    },
                })?;
            let mut chunks = Vec::new();
            let mut body = response.body;
            while let Some(chunk) = body.recv().await {
                chunks.push(chunk.map_err(|error| LlamaError::Unreachable {
                    server_url: request_url.clone(),
                    detail: error.to_string(),
                })?);
            }
            let bytes = chunks.concat();
            Ok((
                response.status,
                Box::new(BufferedBody::whole(bytes))
                    as Box<dyn crate::extensions::llama::client::LlamaBody>,
            ))
        })
    }
}

/// The live `llama.cpp` extension: provider registration plus the `/llama` command.
///
/// Built where the session's registry exists; the command handler then runs without further
// host plumbing, because a command's `&dyn ExtensionHost` carries no registry.
pub struct LlamaBuiltin {
    controller: LlamaProviderController,
    registry: Arc<ModelRegistry>,
    fetch: Arc<ReqwestLlamaFetch>,
}

impl LlamaBuiltin {
    /// A builtin over the session's registry, with the router auth it resolves per call.
    #[must_use]
    pub fn new(registry: Arc<ModelRegistry>) -> Self {
        let fetch = Arc::new(ReqwestLlamaFetch::new());
        let adapter = Arc::new(dpi_ai::openai_completions_provider::AdapterContext {
            http: Arc::new(dpi_ai::http::ReqwestClient::new()),
            clock: dpi_ai::clock::Clock::host(),
            hooks: dpi_ai_core::RequestHooks::default(),
            runtime: None,
        });
        let controller = create_llama_provider(adapter);
        Self {
            controller,
            registry,
            fetch,
        }
    }

    /// Registers the provider snapshot, `dpi.registerProvider(provider)`.
    ///
    /// # Errors
    ///
    /// The registry's refusal for an empty provider id.
    pub fn register(&self) -> Result<(), String> {
        self.registry
            .register_native_provider(self.controller.provider()?)
    }

    async fn configured_client(&self) -> Result<LlamaClient, String> {
        let auth = self
            .registry
            .get_provider_auth(LLAMA_PROVIDER_ID)
            .await
            .map_err(|error| error.message.clone())?;
        let Some(auth) = auth else {
            return Err(LLAMA_LOGIN_HINT.to_owned());
        };
        let url = auth
            .env
            .as_ref()
            .and_then(|env| env.get("LLAMA_BASE_URL"))
            .cloned()
            .or(auth.auth.base_url.clone())
            .unwrap_or_default();
        let url = normalize_llama_server_url(&url).map_err(|error| error.to_string())?;
        LlamaClient::new(
            &url,
            auth.auth.api_key.clone(),
            Arc::clone(&self.fetch) as Arc<dyn LlamaFetch>,
        )
        .map_err(|error| error.to_string())
    }

    async fn sync_catalog(&self, client: &LlamaClient) -> Result<Vec<LlamaModelInfo>, String> {
        let catalog = client
            .list(false, None)
            .await
            .map_err(|error| connection_message(&error.to_string()))?;
        self.controller
            .set_catalog(&catalog, client.server_url(), false)
            .map_err(|error| error.to_string())?;
        let outcome = self
            .registry
            .refresh(Some(&[LLAMA_PROVIDER_ID.to_owned()]), true, None)
            .await;
        if outcome.aborted {
            return Err("Model catalog refresh timed out.".to_owned());
        }
        if let Some((_, error)) = outcome
            .errors
            .iter()
            .find(|(provider, _)| provider == LLAMA_PROVIDER_ID)
        {
            return Err(error.clone());
        }
        // Re-register so the registry lists what the router just reported; the controller's
        // catalog is live but the registered snapshot is not.
        self.register()?;
        Ok(catalog)
    }

    async fn run_command(&self, args: &str) -> Result<String, String> {
        let argv: Vec<&str> = args.split_whitespace().collect();
        match argv.as_slice() {
            [] | ["list"] => self.list().await,
            ["load", id] => self.load(id, false).await,
            ["load", id, flag] if *flag == "--replace" => self.load(id, true).await,
            ["unload", id] => self.unload(id).await,
            ["download", repo] => self.download(repo).await,
            _ => Ok("Usage: /llama [list | load <id> [--replace] | unload <id> | download <repo[:quant]>]".to_owned()),
        }
    }

    async fn list(&self) -> Result<String, String> {
        let client = self.configured_client().await?;
        let catalog = self.sync_catalog(&client).await?;
        if catalog.is_empty() {
            return Ok(format!("No models on {}", client.server_url()));
        }
        let mut lines = vec![format!("Models on {}:", client.server_url())];
        for model in &catalog {
            lines.push(format!("  {} [{:?}]", model.id, model.status.value));
        }
        Ok(lines.join("\n"))
    }

    async fn load(&self, id: &str, replace: bool) -> Result<String, String> {
        let client = self.configured_client().await?;
        let catalog = self.sync_catalog(&client).await?;
        let Some(target) = catalog.iter().find(|model| model.id == id) else {
            return Ok(format!("No model {id} on the router"));
        };
        if is_loaded(target.status.value) {
            return Ok(format!("{id} is already loaded"));
        }
        if replace {
            for model in catalog
                .iter()
                .filter(|model| model.id != target.id && is_loaded(model.status.value))
            {
                client
                    .unload_and_wait(&model.id, None)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        if let Err(error) = client
            .load_and_wait(&target.id, &mut progress_sink(), None)
            .await
        {
            if replace {
                self.restore_loaded(&client, &catalog, &target.id).await?;
            }
            return Err(error.to_string());
        }
        let refreshed = self.sync_catalog(&client).await?;
        let state = refreshed
            .iter()
            .find(|model| model.id == target.id)
            .map(|model| model.status.value)
            .unwrap_or(LlamaModelStatus::Unloaded);
        Ok(if state == LlamaModelStatus::Loaded {
            format!("Loaded {id}")
        } else {
            format!("Load started for {id}")
        })
    }

    async fn restore_loaded(
        &self,
        client: &LlamaClient,
        catalog: &[LlamaModelInfo],
        except: &str,
    ) -> Result<(), String> {
        for model in catalog
            .iter()
            .filter(|model| model.id != except && is_loaded(model.status.value))
        {
            client
                .load_and_wait(&model.id, &mut progress_sink(), None)
                .await
                .map_err(|error| error.to_string())?;
        }
        self.sync_catalog(client).await?;
        Ok(())
    }

    async fn unload(&self, id: &str) -> Result<String, String> {
        let client = self.configured_client().await?;
        client
            .unload_and_wait(id, None)
            .await
            .map_err(|error| error.to_string())?;
        self.sync_catalog(&client).await?;
        Ok(format!("Unloaded {id}"))
    }

    async fn download(&self, repo: &str) -> Result<String, String> {
        let client = self.configured_client().await?;
        client
            .download_and_wait(repo, &mut progress_sink(), None)
            .await
            .map_err(|error| error.to_string())?;
        self.sync_catalog(&client).await?;
        Ok(format!("Downloaded {repo}"))
    }
}

fn no_progress(_: crate::extensions::llama::client::LlamaProgress) {}

fn progress_sink() -> fn(crate::extensions::llama::client::LlamaProgress) {
    no_progress
}

fn is_loaded(status: LlamaModelStatus) -> bool {
    matches!(
        status,
        LlamaModelStatus::Loaded | LlamaModelStatus::Sleeping
    )
}

fn connection_message(message: &str) -> String {
    let lowered = message.to_lowercase();
    if lowered.contains("fetch failed")
        || lowered.contains("timeout")
        || lowered.contains("network")
    {
        return "Could not connect to the server.".to_owned();
    }
    message.to_owned()
}

#[async_trait]
impl Extension for LlamaBuiltin {
    fn name(&self) -> &str {
        "llama.cpp"
    }

    fn path(&self) -> &str {
        "builtin:llama.cpp"
    }

    async fn on_event(
        &mut self,
        _event: &crate::extensions::ExtensionEvent,
        _host: &dyn crate::extensions::ExtensionHost,
    ) -> Result<ExtensionReply, ExtensionError> {
        Ok(ExtensionReply::none())
    }

    async fn call_command(
        &mut self,
        name: &str,
        args: &str,
    ) -> Option<Result<dpi_ai_core::JsonValue, ExtensionError>> {
        if name != "llama" {
            return None;
        }
        let result = self.run_command(args).await;
        Some(match result {
            Ok(text) => Ok(dpi_ai_core::JsonValue::from(text)),
            Err(message) => Err(ExtensionError::new("builtin:llama.cpp", "command", message)),
        })
    }
}
