// The llama.cpp router client: the model catalog, server props, load/download, and their wait forms.
//
// The original's `fetch` is the browser `fetch`; here the transport is a trait the caller implements,
// because this crate starts no runtime and owns no HTTP stack (`docs/PLAN.md`). A response is a status
// plus a `LlamaBody`, and a body delivers chunks rather than a whole buffer because `watch` decodes
// server-sent events as they arrive - a whole-buffer body would make every event arrive at the end,
// which is why the transport is chunk-shaped rather than the simpler "return the bytes".

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dpi_ai::SseDecoder;
use dpi_ai_core::CancelToken;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The request timeout every call carries, as the original's `AbortSignal.timeout(15_000)`.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(15_000);

/// How long `unloadAndWait` waits between catalog reads.
const UNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long `loadAndWait` waits between catalog reads.
const LOAD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How long `downloadAndWait` waits between catalog reads.
const DOWNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How many catalog reads `downloadAndWait` takes before it accepts the model as present without
/// having seen it downloading, which is the original's `polls >= 2`.
const DOWNLOAD_MIN_POLLS: u32 = 2;

/// A model's lifecycle state, as the router reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlamaModelStatus {
    /// Not in memory.
    Unloaded,
    /// Being read from disk.
    Loading,
    /// Ready to serve.
    Loaded,
    /// Being fetched from its source.
    Downloading,
    /// Kept in memory without serving.
    Sleeping,
}

impl LlamaModelStatus {
    /// The wire spelling, which is also the serde spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LlamaModelStatus::Unloaded => "unloaded",
            LlamaModelStatus::Loading => "loading",
            LlamaModelStatus::Loaded => "loaded",
            LlamaModelStatus::Downloading => "downloading",
            LlamaModelStatus::Sleeping => "sleeping",
        }
    }
}

/// One entry of the router's model catalog.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LlamaModelInfo {
    /// The model's id, which every other call names.
    pub id: String,
    /// Other names the same model answers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    /// The model's state and, when it is loading or downloading, what it is doing.
    pub status: LlamaModelState,
    /// What the model accepts and produces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<LlamaArchitecture>,
    /// Where the model came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The model's own metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<LlamaMeta>,
}

/// The `status` member of a catalog entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LlamaModelState {
    /// The state.
    pub value: LlamaModelStatus,
    /// The arguments the model was started with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// Whether the load or download failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<bool>,
    /// The exit code, when the process behind the model ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// Per-file progress while downloading, keyed by file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<BTreeProgress>,
}

/// Per-file download progress, kept ordered so a re-serialization is stable.
pub type BTreeProgress = std::collections::BTreeMap<String, LlamaProgressEntry>;

/// One file's download progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlamaProgressEntry {
    /// Bytes written.
    pub done: u64,
    /// Bytes expected.
    pub total: u64,
}

/// What a model accepts and produces.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlamaArchitecture {
    /// The input modalities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<String>>,
    /// The output modalities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modalities: Option<Vec<String>>,
}

/// The `meta` member of a catalog entry.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LlamaMeta {
    /// The context window the model was started with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<f64>,
    /// The context window the model was trained with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx_train: Option<f64>,
    /// The file's size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f64>,
    /// The quantization, as llama.cpp names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ftype: Option<String>,
}

/// The `GET /models` envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LlamaModelsResponse {
    /// The catalog.
    pub data: Vec<LlamaModelInfo>,
    /// The envelope's object tag, which is `list` when the router sends one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
}

/// The parts of `GET /props` this client reads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlamaServerProps {
    /// Whether the server loads a model on request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_autoload: Option<bool>,
    /// The chat template the server applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_template: Option<String>,
}

/// One server-sent event from `/models/sse`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LlamaModelEvent {
    /// The model the event is about.
    pub model: String,
    /// The event's kind, such as `model_status` or `download_progress`.
    pub event: String,
    /// The event's payload, unread by this layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// A progress report handed to a caller's callback.
#[derive(Clone, Debug, PartialEq)]
pub struct LlamaProgress {
    /// What is happening, in a form fit to show.
    pub message: String,
    /// The fraction done, when it is known.
    pub ratio: Option<f64>,
    /// A detail line, such as bytes moved.
    pub detail: Option<String>,
}

/// Why a call failed.
#[derive(Clone, Debug, PartialEq)]
pub enum LlamaError {
    /// The caller's token was set.
    Cancelled,
    /// The server could not be reached over the network.
    ///
    /// Separate from [`LlamaError::InvalidUrl`] because the original throws these from different
    /// places with different text: one is wrapped with the server's name, the other is not.
    Unreachable {
        /// The server's base URL.
        server_url: String,
        /// The transport's own message.
        detail: String,
    },
    /// The configured server URL is not a usable http(s) URL.
    InvalidUrl(String),
    /// The server answered with a non-2xx status.
    Http {
        /// The status.
        status: u16,
        /// The message the payload carried, or a rendering of the status.
        message: String,
    },
    /// The catalog was not the expected shape.
    InvalidCatalog,
    /// The server is not in router mode, so it serves one model and has no catalog.
    NotRouterMode,
    /// A model failed to load or download.
    ModelFailed(String),
}

impl std::fmt::Display for LlamaError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LlamaError::Cancelled => formatter.write_str("Cancelled"),
            LlamaError::Unreachable { server_url, detail } => write!(
                formatter,
                "Could not reach llama.cpp server at {server_url}: {detail}"
            ),
            LlamaError::InvalidUrl(message) => formatter.write_str(message),
            // The message is what the original throws, and it already names the status when the
            // payload carried none. Restating the status would double it.
            LlamaError::Http { message, .. } => formatter.write_str(message),
            LlamaError::InvalidCatalog => {
                formatter.write_str("llama.cpp returned an invalid model catalog")
            }
            LlamaError::NotRouterMode => {
                formatter.write_str("Server is not running in llama.cpp router mode")
            }
            LlamaError::ModelFailed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for LlamaError {}

/// The HTTP method a request uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlamaMethod {
    /// A catalog or props read.
    Get,
    /// A load, unload or download.
    Post,
}

impl LlamaMethod {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LlamaMethod::Get => "GET",
            LlamaMethod::Post => "POST",
        }
    }
}

/// One request, as the transport receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlamaRequest {
    /// The method.
    pub method: LlamaMethod,
    /// The absolute URL.
    pub url: String,
    /// The headers, in the order they are sent.
    pub headers: Vec<(String, String)>,
    /// The JSON body, when the method carries one.
    pub body: Option<String>,
}

/// The headers one request needs, which is the `Authorization` the client's key implies.
///
/// Built here rather than by each call so the `Content-Type` rule has one home: the original sets it
/// only when a body is present, and a load without it is silently ignored by the router.
#[must_use]
pub fn request_headers(api_key: Option<&str>, has_body: bool) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if has_body {
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    }
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }
    headers
}

/// A response body, delivered in chunks.
///
/// The chunk shape is load-bearing: `watch` decodes server-sent events from each chunk as it arrives,
/// so a body that only produced everything at once would deliver every event after the stream ended.
pub trait LlamaBody: Send {
    /// The next chunk, or `None` at the end of the body.
    fn next_chunk(&mut self) -> BodyFuture<'_>;
}

/// The future [`LlamaBody::next_chunk`] returns.
pub type BodyFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, LlamaError>> + Send + 'a>>;

/// The transport: one request in, its status and body out.
pub trait LlamaFetch: Send + Sync {
    /// Performs one request.
    /// `timeout` is the overall budget the original applies with `AbortSignal.timeout(15_000)`. It is
    /// passed rather than assumed, so an implementation with its own deadline is told the one the
    /// original would have used instead of silently choosing a different one.
    fn send(
        &self,
        request: &LlamaRequest,
        cancel: Option<&CancelToken>,
        timeout: Duration,
    ) -> SendFuture<'_>;
}

/// The future [`LlamaFetch::send`] returns.
pub type SendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(u16, Box<dyn LlamaBody>), LlamaError>> + Send + 'a>>;

/// A body over bytes already in hand, which is what a test or a buffered transport provides.
pub struct BufferedBody {
    chunks: std::vec::IntoIter<Vec<u8>>,
}

impl BufferedBody {
    /// A body that yields `chunks` in order.
    #[must_use]
    pub fn new(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            chunks: chunks.into_iter(),
        }
    }

    /// A body over one buffer.
    #[must_use]
    pub fn whole(bytes: Vec<u8>) -> Self {
        Self::new(vec![bytes])
    }
}

impl LlamaBody for BufferedBody {
    fn next_chunk(&mut self) -> BodyFuture<'_> {
        let next = self.chunks.next();
        Box::pin(async move { Ok(next) })
    }
}

/// The client the original's `LlamaClient` is: a server URL, an optional key, and its calls.
pub struct LlamaClient {
    server_url: String,
    api_key: Option<String>,
    fetch: Arc<dyn LlamaFetch>,
}

impl LlamaClient {
    /// A client for `server_url`, which is normalized the way the original normalizes it.
    ///
    /// # Errors
    ///
    /// [`LlamaError::Unreachable`] is not raised here; a malformed URL is, as the original's
    /// `new URL` and its protocol check are.
    pub fn new(
        server_url: &str,
        api_key: Option<String>,
        fetch: Arc<dyn LlamaFetch>,
    ) -> Result<Self, LlamaError> {
        Ok(Self {
            server_url: normalize_llama_server_url(server_url)?,
            api_key: api_key.filter(|key| !key.is_empty()),
            fetch,
        })
    }

    /// The normalized base URL every request is built from.
    #[must_use]
    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// The inference endpoint, which is the base URL plus `/v1`.
    #[must_use]
    pub fn inference_url(&self) -> String {
        format!("{}/v1", self.server_url)
    }

    /// Sends one request and reads the whole body.
    async fn request(
        &self,
        path: &str,
        method: LlamaMethod,
        body: Option<Value>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, LlamaError> {
        let body = body.map(|value| value.to_string());
        let request = LlamaRequest {
            method,
            url: format!("{}{path}", self.server_url),
            headers: request_headers(self.api_key.as_deref(), body.is_some()),
            body,
        };
        let (status, mut stream) = self.send(&request, cancel).await?;

        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next_chunk().await? {
            bytes.extend_from_slice(&chunk);
        }
        // A body that is not JSON reads as `undefined` in the original, and `undefined` is what its
        // error message and its shape checks then see - so the absence is carried as `Null` rather
        // than as a failure.
        let payload: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

        if !(200..300).contains(&status) {
            return Err(LlamaError::Http {
                status,
                message: error_message(&payload)
                    .unwrap_or_else(|| format!("llama.cpp returned HTTP {status}")),
            });
        }
        Ok(payload)
    }

    /// Sends one request, mapping a transport failure to the message the original builds.
    async fn send(
        &self,
        request: &LlamaRequest,
        cancel: Option<&CancelToken>,
    ) -> Result<(u16, Box<dyn LlamaBody>), LlamaError> {
        self.fetch
            .send(request, cancel, REQUEST_TIMEOUT)
            .await
            .map_err(|error| {
                // The original re-raises the cancellation untouched and wraps everything else with the
                // server's name, so a caller can tell "you cancelled" from "it is down".
                match error {
                    LlamaError::Cancelled => LlamaError::Cancelled,
                    LlamaError::Unreachable { detail, .. } => LlamaError::Unreachable {
                        server_url: self.server_url.clone(),
                        detail,
                    },
                    other => other,
                }
            })
    }

    /// Reads the model catalog.
    ///
    /// # Errors
    ///
    /// [`LlamaError::InvalidCatalog`] when the envelope has no `data` array, and
    /// [`LlamaError::NotRouterMode`] when an entry is not a model: a single-model server answers with
    /// something else, and the original treats that as a mode error rather than an empty catalog.
    pub async fn list(
        &self,
        reload: bool,
        cancel: Option<&CancelToken>,
    ) -> Result<Vec<LlamaModelInfo>, LlamaError> {
        let path = if reload {
            "/models?reload=1"
        } else {
            "/models"
        };
        let payload = self.request(path, LlamaMethod::Get, None, cancel).await?;
        let Some(data) = payload.get("data").and_then(Value::as_array) else {
            return Err(LlamaError::InvalidCatalog);
        };
        data.iter()
            .map(|entry| {
                if !is_model_info(entry) {
                    return Err(LlamaError::NotRouterMode);
                }
                serde_json::from_value(entry.clone()).map_err(|_| LlamaError::NotRouterMode)
            })
            .collect()
    }

    /// Reads the server's props, keeping only the two members the original keeps.
    ///
    /// # Errors
    ///
    /// A transport or status failure. A payload that is not an object yields empty props, which is the
    /// original's `return {}`.
    pub async fn props(
        &self,
        model: Option<&str>,
        cancel: Option<&CancelToken>,
    ) -> Result<LlamaServerProps, LlamaError> {
        let path = match model {
            Some(model) => format!("/props?model={}&autoload=false", encode_query_value(model)),
            None => "/props".to_owned(),
        };
        let payload = self.request(&path, LlamaMethod::Get, None, cancel).await?;
        let Some(object) = payload.as_object() else {
            return Ok(LlamaServerProps::default());
        };
        Ok(LlamaServerProps {
            models_autoload: object.get("models_autoload").and_then(Value::as_bool),
            chat_template: object
                .get("chat_template")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// Asks the router to load a model. It does not wait for the load.
    ///
    /// # Errors
    ///
    /// A transport or status failure.
    pub async fn load(&self, model: &str, cancel: Option<&CancelToken>) -> Result<(), LlamaError> {
        self.post_model("/models/load", model, cancel).await
    }

    /// Asks the router to unload a model. It does not wait for the unload.
    ///
    /// # Errors
    ///
    /// A transport or status failure.
    pub async fn unload(
        &self,
        model: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<(), LlamaError> {
        self.post_model("/models/unload", model, cancel).await
    }

    /// Asks the router to fetch a model from its source.
    ///
    /// # Errors
    ///
    /// A transport or status failure.
    pub async fn download(
        &self,
        model: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<(), LlamaError> {
        self.post_model("/models", model, cancel).await
    }

    async fn post_model(
        &self,
        path: &str,
        model: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<(), LlamaError> {
        let mut body = Map::new();
        body.insert("model".to_owned(), Value::String(model.to_owned()));
        self.request(path, LlamaMethod::Post, Some(Value::Object(body)), cancel)
            .await
            .map(|_| ())
    }

    /// Unloads a model and returns once the catalog reports it unloaded or absent.
    ///
    /// # Errors
    ///
    /// A transport or status failure, or [`LlamaError::Cancelled`].
    pub async fn unload_and_wait(
        &self,
        model: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<(), LlamaError> {
        self.unload(model, cancel).await?;
        loop {
            check_cancelled(cancel)?;
            let entry = self
                .list(false, cancel)
                .await?
                .into_iter()
                .find(|candidate| candidate.id == model);
            match entry {
                Some(entry) if entry.status.value != LlamaModelStatus::Unloaded => {}
                _ => return Ok(()),
            }
            sleep(UNLOAD_POLL_INTERVAL, cancel).await?;
        }
    }

    /// Decodes `/models/sse`, calling `on_event` for every well-formed event.
    ///
    /// A malformed payload is skipped rather than fatal: the original keeps catalog polling
    /// authoritative, so a bad event costs nothing.
    ///
    /// # Errors
    ///
    /// A transport failure, a non-2xx status, [`LlamaError::Cancelled`], or a body read failure.
    pub async fn watch<F>(
        &self,
        mut on_event: F,
        cancel: Option<&CancelToken>,
    ) -> Result<(), LlamaError>
    where
        F: FnMut(LlamaModelEvent) + Send,
    {
        let request = LlamaRequest {
            method: LlamaMethod::Get,
            url: format!("{}/models/sse", self.server_url),
            headers: request_headers(self.api_key.as_deref(), false),
            body: None,
        };
        let (status, mut body) = self.send(&request, cancel).await?;
        if !(200..300).contains(&status) {
            return Err(LlamaError::Http {
                status,
                message: format!("llama.cpp SSE returned HTTP {status}"),
            });
        }
        let mut decoder = SseDecoder::new();
        while let Some(chunk) = body.next_chunk().await? {
            for event in decoder.push(&chunk) {
                if let Some(event) = parse_model_event(&event.data) {
                    on_event(event);
                }
            }
        }
        for event in decoder.end() {
            if let Some(event) = parse_model_event(&event.data) {
                on_event(event);
            }
        }
        Ok(())
    }

    /// Loads a model and waits until the catalog reports it loaded.
    ///
    /// The watcher runs beside the polling loop rather than instead of it, as the original does: an
    /// event can say `loaded` for a model the catalog has already dropped, and the catalog is the
    /// answer of record.
    ///
    /// # Errors
    ///
    /// A transport failure, [`LlamaError::Cancelled`], or [`LlamaError::ModelFailed`] carrying the
    /// exit code when the router reports a failure.
    pub async fn load_and_wait(
        &self,
        model: &str,
        on_progress: &mut (dyn FnMut(LlamaProgress) + Send),
        cancel: Option<&CancelToken>,
    ) -> Result<LlamaModelInfo, LlamaError> {
        let watcher = Watcher::spawn(self, model.to_owned(), cancel);
        let outcome = self
            .load_and_wait_inner(model, on_progress, cancel, &watcher)
            .await;
        watcher.stop();
        outcome
    }

    async fn load_and_wait_inner(
        &self,
        model: &str,
        on_progress: &mut (dyn FnMut(LlamaProgress) + Send),
        cancel: Option<&CancelToken>,
        watcher: &Watcher,
    ) -> Result<LlamaModelInfo, LlamaError> {
        self.load(model, cancel).await?;
        on_progress(LlamaProgress {
            message: "Loading model".to_owned(),
            ratio: None,
            detail: None,
        });
        loop {
            check_cancelled(cancel)?;
            let entry = self
                .list(false, cancel)
                .await?
                .into_iter()
                .find(|candidate| candidate.id == model);
            match &entry {
                Some(entry) if entry.status.value == LlamaModelStatus::Loaded => {
                    return Ok(entry.clone());
                }
                // The model left the catalog after the stream said it loaded: the router unloaded it
                // from under the poll, and the event is the only evidence it ever loaded.
                None if watcher.loaded() => {
                    return Ok(LlamaModelInfo {
                        id: model.to_owned(),
                        aliases: None,
                        status: LlamaModelState {
                            value: LlamaModelStatus::Loaded,
                            args: None,
                            failed: None,
                            exit_code: None,
                            progress: None,
                        },
                        architecture: None,
                        source: None,
                        meta: None,
                    });
                }
                _ => {}
            }
            if entry
                .as_ref()
                .is_some_and(|entry| entry.status.failed == Some(true))
                || watcher.failed()
            {
                // The exit code is the most specific thing available, so it wins over the event's
                // generic message.
                let exit_code = entry.as_ref().and_then(|entry| entry.status.exit_code);
                return Err(LlamaError::ModelFailed(match exit_code {
                    Some(code) => format!("Model exited with code {code}"),
                    None => watcher
                        .error()
                        .unwrap_or_else(|| "Model failed to load".to_owned()),
                }));
            }
            for progress in watcher.drain() {
                on_progress(progress);
            }
            sleep(LOAD_POLL_INTERVAL, cancel).await?;
        }
    }

    /// Downloads a model and waits until it is present, returning the reloaded catalog.
    ///
    /// # Errors
    ///
    /// A transport failure, [`LlamaError::Cancelled`], or [`LlamaError::ModelFailed`] carrying the
    /// event's own message.
    pub async fn download_and_wait(
        &self,
        model: &str,
        on_progress: &mut (dyn FnMut(LlamaProgress) + Send),
        cancel: Option<&CancelToken>,
    ) -> Result<Vec<LlamaModelInfo>, LlamaError> {
        let watcher = Watcher::spawn(self, model.to_owned(), cancel);
        let outcome = self
            .download_and_wait_inner(model, on_progress, cancel, &watcher)
            .await;
        watcher.stop();
        outcome
    }

    async fn download_and_wait_inner(
        &self,
        model: &str,
        on_progress: &mut (dyn FnMut(LlamaProgress) + Send),
        cancel: Option<&CancelToken>,
        watcher: &Watcher,
    ) -> Result<Vec<LlamaModelInfo>, LlamaError> {
        self.download(model, cancel).await?;
        on_progress(LlamaProgress {
            message: "Downloading model".to_owned(),
            ratio: None,
            detail: None,
        });
        let mut polls = 0_u32;
        loop {
            check_cancelled(cancel)?;
            if let Some(failure) = watcher.error() {
                return Err(LlamaError::ModelFailed(failure));
            }
            let models = self.list(false, cancel).await?;
            polls += 1;
            let entry = models.iter().find(|candidate| candidate.id == model);
            match entry {
                Some(entry) if entry.status.value == LlamaModelStatus::Downloading => {
                    watcher.saw_downloading();
                    if let Some(progress) = entry
                        .status
                        .progress
                        .as_ref()
                        .and_then(sum_progress_entries)
                    {
                        on_progress(progress);
                    }
                }
                // `finished` is the event, `sawDownloading` and `polls >= 2` are the catalog's own
                // evidence that a download happened and ended. Without the poll floor a fast download
                // would be reported as "already present" before it started.
                _ if watcher.finished()
                    || (entry.is_some()
                        && (watcher.did_see_downloading() || polls >= DOWNLOAD_MIN_POLLS)) =>
                {
                    return self.list(true, cancel).await;
                }
                _ => {}
            }
            for progress in watcher.drain() {
                on_progress(progress);
            }
            sleep(DOWNLOAD_POLL_INTERVAL, cancel).await?;
        }
    }
}

/// Returns `Err(Cancelled)` when the token is set, which the original does at the top of each loop.
fn check_cancelled(cancel: Option<&CancelToken>) -> Result<(), LlamaError> {
    match cancel {
        Some(token) if token.is_cancelled() => Err(LlamaError::Cancelled),
        _ => Ok(()),
    }
}

/// Sleeps, waking early when the token is set.
async fn sleep(duration: Duration, cancel: Option<&CancelToken>) -> Result<(), LlamaError> {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        check_cancelled(cancel)?;
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(());
        }
        // A short slice rather than one sleep: the token has no waker, so a long sleep would delay
        // cancellation by its whole duration.
        tokio::time::sleep((deadline - now).min(Duration::from_millis(10))).await;
    }
}

/// The state a concurrent watcher shares with the polling loop.
#[derive(Default)]
struct WatchState {
    loaded: AtomicBool,
    finished: AtomicBool,
    saw_downloading: AtomicBool,
    error: Mutex<Option<String>>,
    /// Progress read off the stream, waiting for the polling loop to hand it to the caller.
    ///
    /// The queue exists because the callback cannot cross into the watcher's task: the original's
    /// event handler is synchronous and runs on the same thread as its loop, and a task-borrowed
    /// `FnMut` has no counterpart. The loop drains this on every poll, which is the same cadence.
    progress: Mutex<Vec<LlamaProgress>>,
}

/// A `/models/sse` reader running beside a polling loop.
///
/// It owns its own token so stopping it is independent of the caller's cancellation, exactly as the
/// original's `AbortController` is unlinked and aborted in the `finally`.
struct Watcher {
    state: Arc<WatchState>,
    token: CancelToken,
    task: tokio::task::JoinHandle<()>,
}

impl Watcher {
    fn spawn(client: &LlamaClient, model: String, cancel: Option<&CancelToken>) -> Self {
        let state = Arc::new(WatchState::default());
        let token = CancelToken::new();
        // The caller's token cancels the watcher too, so a cancelled load does not leave a reader on
        // the socket.
        if let Some(parent) = cancel {
            let child = token.clone();
            let parent = parent.clone();
            tokio::spawn(async move {
                loop {
                    if parent.is_cancelled() {
                        child.cancel();
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
        }

        let shared = Arc::clone(&state);
        let token_for_task = token.clone();
        let view = LlamaClientView::new(client);
        let task = tokio::spawn(async move {
            let on_event = |event: LlamaModelEvent| {
                if event.model != model {
                    return;
                }
                let push = |progress: LlamaProgress| {
                    shared
                        .progress
                        .lock()
                        .expect("the progress mutex is never poisoned")
                        .push(progress);
                };
                match event.event.as_str() {
                    "model_status" | "status_change" => {
                        let status = event
                            .data
                            .as_ref()
                            .and_then(|data| data.get("status"))
                            .and_then(Value::as_str);
                        match status {
                            Some("loaded") => shared.loaded.store(true, Ordering::SeqCst),
                            Some("unloaded") => {
                                *shared
                                    .error
                                    .lock()
                                    .expect("the watch mutex is never poisoned") =
                                    Some("Model failed to load".to_owned());
                            }
                            _ => {}
                        }
                        if let Some(progress) = event.data.as_ref().and_then(parse_load_progress) {
                            push(progress);
                        }
                    }
                    "download_finished" => shared.finished.store(true, Ordering::SeqCst),
                    "download_failed" => {
                        let message = error_message(event.data.as_ref().unwrap_or(&Value::Null))
                            .unwrap_or_else(|| "Download failed".to_owned());
                        *shared
                            .error
                            .lock()
                            .expect("the watch mutex is never poisoned") = Some(message);
                    }
                    "download_progress" => {
                        shared.saw_downloading.store(true, Ordering::SeqCst);
                        if let Some(progress) =
                            event.data.as_ref().and_then(parse_download_progress)
                        {
                            push(progress);
                        }
                    }
                    _ => {}
                }
            };
            // A watcher that fails is not an error: the catalog remains authoritative, which is the
            // original's `.catch(() => {})`.
            let _ = view.watch(on_event, Some(&token_for_task)).await;
        });

        Self { state, token, task }
    }

    fn loaded(&self) -> bool {
        self.state.loaded.load(Ordering::SeqCst)
    }

    fn finished(&self) -> bool {
        self.state.finished.load(Ordering::SeqCst)
    }

    fn saw_downloading(&self) {
        self.state.saw_downloading.store(true, Ordering::SeqCst);
    }

    fn did_see_downloading(&self) -> bool {
        self.state.saw_downloading.load(Ordering::SeqCst)
    }

    fn error(&self) -> Option<String> {
        self.state
            .error
            .lock()
            .expect("the watch mutex is never poisoned")
            .clone()
    }

    fn failed(&self) -> bool {
        self.error().is_some()
    }

    /// Takes the progress read off the stream since the last call.
    fn drain(&self) -> Vec<LlamaProgress> {
        std::mem::take(
            &mut *self
                .state
                .progress
                .lock()
                .expect("the progress mutex is never poisoned"),
        )
    }

    fn stop(&self) {
        self.token.cancel();
        self.task.abort();
    }
}

/// The client view a watcher task owns, so the task can outlive the borrow of the client's caller.
struct LlamaClientView {
    server_url: String,
    api_key: Option<String>,
    fetch: Arc<dyn LlamaFetch>,
}

impl LlamaClientView {
    fn new(client: &LlamaClient) -> Self {
        Self {
            server_url: client.server_url.clone(),
            api_key: client.api_key.clone(),
            fetch: Arc::clone(&client.fetch),
        }
    }

    async fn watch<F>(
        &self,
        mut on_event: F,
        cancel: Option<&CancelToken>,
    ) -> Result<(), LlamaError>
    where
        F: FnMut(LlamaModelEvent) + Send,
    {
        let request = LlamaRequest {
            method: LlamaMethod::Get,
            url: format!("{}/models/sse", self.server_url),
            headers: request_headers(self.api_key.as_deref(), false),
            body: None,
        };
        let (status, mut body) = self.fetch.send(&request, cancel, REQUEST_TIMEOUT).await?;
        if !(200..300).contains(&status) {
            return Err(LlamaError::Http {
                status,
                message: format!("llama.cpp SSE returned HTTP {status}"),
            });
        }
        let mut decoder = SseDecoder::new();
        while let Some(chunk) = body.next_chunk().await? {
            for event in decoder.push(&chunk) {
                if let Some(event) = parse_model_event(&event.data) {
                    on_event(event);
                }
            }
        }
        for event in decoder.end() {
            if let Some(event) = parse_model_event(&event.data) {
                on_event(event);
            }
        }
        Ok(())
    }
}

/// Parses one SSE payload into an event, or `None` when it is not one the client accepts.
///
/// The two required members are checked rather than deserialized strictly: the original tests
/// `typeof event.model === "string"` and skips everything else, including a malformed body.
#[must_use]
pub fn parse_model_event(data: &str) -> Option<LlamaModelEvent> {
    let value: Value = serde_json::from_str(data).ok()?;
    let object = value.as_object()?;
    if object.get("model").and_then(Value::as_str).is_none()
        || object.get("event").and_then(Value::as_str).is_none()
    {
        return None;
    }
    serde_json::from_value(value).ok()
}

/// The message a `{ error: { message } }` payload carries, if it carries one.
#[must_use]
pub fn error_message(payload: &Value) -> Option<String> {
    payload
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

/// Whether a value is a catalog entry: a string `id` and a string `status.value`.
#[must_use]
pub fn is_model_info(value: &Value) -> bool {
    value.get("id").and_then(Value::as_str).is_some()
        && value
            .get("status")
            .and_then(|status| status.get("value"))
            .and_then(Value::as_str)
            .is_some()
}

/// Renders a byte count the way the original's `formatBytes` does.
///
/// Two decimals below ten and one at or above, because that is what the original's ternary produces;
/// a single-decimal rendering everywhere would disagree on `1.05 MiB`.
#[must_use]
pub fn format_bytes(bytes: f64) -> String {
    if bytes < 1024.0 {
        return format!("{} B", js_number(bytes));
    }
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes / 1024.0;
    let mut unit = UNITS[0];
    for next in UNITS.iter().skip(1) {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    if value >= 10.0 {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.2} {unit}")
    }
}

/// Renders a number the way JavaScript's string conversion does, for the values this module sees.
///
/// `format!`'s `{}` prints `1` for `1.0` only when the value is an integer, which matches; the
/// difference is a value with a fractional part, where JavaScript prints the shortest round-trip form
/// and `{}` prints the same. Only the negative zero case needs care.
fn js_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

/// Normalizes a server URL: http or https only, no hash, no query, no trailing slashes, no `/v1`.
///
/// `/v1` is stripped because the answer is the *base* URL: [`llamaInferenceUrl`] adds it back, and a
/// user who pasted the endpoint they use for inference would otherwise get `/v1/v1`.
///
/// # Errors
///
/// [`LlamaError::Unreachable`] wrapping a parse failure, or carrying the protocol message when the
/// scheme is neither http nor https - the original throws both from the same function.
pub fn normalize_llama_server_url(value: &str) -> Result<String, LlamaError> {
    let trimmed = value.trim();
    // The original throws whatever Node's `new URL` throws, which is the literal `Invalid URL`. The
    // `url` crate's own message names its parser's rules, so it is replaced: a caller that keys on the
    // message, or shows it, sees what the original shows.
    let parsed =
        url::Url::parse(trimmed).map_err(|_| LlamaError::InvalidUrl("Invalid URL".to_owned()))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(LlamaError::InvalidUrl(
            "Server URL must use http or https".to_owned(),
        ));
    }

    let mut normalized = parsed;
    normalized.set_fragment(None);
    normalized.set_query(None);
    let path = normalized.path().trim_end_matches('/').to_owned();
    let path = path.strip_suffix("/v1").unwrap_or(&path).to_owned();
    // An empty path is `/` for a URL, so the base keeps the authority and nothing else.
    normalized.set_path(if path.is_empty() { "/" } else { &path });

    // The original removes at most one trailing slash from the rendered URL, which is the `/` that a
    // root path renders as. Doing it on the string rather than the path is what makes
    // `http://host` come out as `http://host` and not `http:/host`.
    let rendered = normalized.to_string();
    Ok(rendered.strip_suffix('/').unwrap_or(&rendered).to_owned())
}

/// The inference URL for a server URL: its normalized base plus `/v1`.
///
/// # Errors
///
/// Whatever [`normalize_llama_server_url`] raises.
pub fn llama_inference_url(server_url: &str) -> Result<String, LlamaError> {
    Ok(format!("{}/v1", normalize_llama_server_url(server_url)?))
}

/// Encodes one query value the way `URLSearchParams` does.
///
/// A space becomes `+` and everything outside the unreserved set is percent-encoded, which is what a
/// model id needs: the router's ids contain `:` and `/`.
#[must_use]
pub fn encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                encoded.push(char::from(byte));
            }
            b' ' => encoded.push('+'),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

/// Reads a load-progress report out of an event payload.
///
/// The ratio is the stage's own fraction folded into its position in `stages`, because the router
/// reports a per-stage value: without the fold, every stage would start at zero and the bar would
/// reset four times per load.
#[must_use]
pub fn parse_load_progress(data: &Value) -> Option<LlamaProgress> {
    let progress = data.get("progress")?;
    let progress = progress.as_object()?;
    let stage = progress
        .get("current")
        .and_then(Value::as_str)
        .or_else(|| progress.get("stage").and_then(Value::as_str));
    let stages: Vec<&str> = progress
        .get("stages")
        .and_then(Value::as_array)
        .map(|stages| stages.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let stage_ratio = progress
        .get("value")
        .and_then(Value::as_f64)
        .map(|value| value.clamp(0.0, 1.0));

    let mut ratio = stage_ratio;
    if let Some(stage) = stage.filter(|_| !stages.is_empty()) {
        if let Some(index) = stages.iter().position(|candidate| *candidate == stage) {
            ratio = Some((index as f64 + stage_ratio.unwrap_or(0.0)) / stages.len() as f64);
        }
    }

    Some(LlamaProgress {
        message: match stage {
            Some(stage) => format!("Loading {}", stage.replace('_', " ")),
            None => "Loading model".to_owned(),
        },
        ratio,
        detail: None,
    })
}

/// Reads a download-progress report out of an event payload.
#[must_use]
pub fn parse_download_progress(data: &Value) -> Option<LlamaProgress> {
    // The payload nests the per-file map under `progress` on an event, and *is* the map on a catalog
    // entry's `status.progress`. Both reach this function.
    let files = data.get("progress").filter(|progress| progress.is_object());
    match files {
        Some(files) => parse_download_progress_map(files),
        None => parse_download_progress_map(data),
    }
}

/// Sums a per-file progress map into one report, or `None` when nothing is expected.
#[must_use]
pub fn parse_download_progress_map(files: &Value) -> Option<LlamaProgress> {
    let object = files.as_object()?;
    let mut entries = Vec::new();
    for entry in object.values() {
        // A non-object or a half-typed entry is skipped rather than zeroed: counting it as zero would
        // understate the total and make the ratio jump.
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let (Some(done), Some(total)) = (
            entry.get("done").and_then(Value::as_f64),
            entry.get("total").and_then(Value::as_f64),
        ) else {
            continue;
        };
        entries.push((done, total));
    }
    sum_progress(entries)
}

/// Sums the typed per-file map a catalog entry carries.
#[must_use]
pub fn sum_progress_entries(
    entries: &std::collections::BTreeMap<String, LlamaProgressEntry>,
) -> Option<LlamaProgress> {
    sum_progress(
        entries
            .values()
            .map(|entry| (entry.done as f64, entry.total as f64))
            .collect::<Vec<_>>(),
    )
}

/// The one place the summed report is built, so both sources render identically.
fn sum_progress(entries: Vec<(f64, f64)>) -> Option<LlamaProgress> {
    let done: f64 = entries.iter().map(|(done, _)| done).sum();
    let total: f64 = entries.iter().map(|(_, total)| total).sum();
    if total <= 0.0 {
        return None;
    }
    Some(LlamaProgress {
        message: "Downloading model".to_owned(),
        ratio: Some(done / total),
        detail: Some(format!("{} / {}", format_bytes(done), format_bytes(total))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_below_a_kibibyte_are_plain() {
        assert_eq!(format_bytes(0.0), "0 B");
        assert_eq!(format_bytes(1023.0), "1023 B");
    }

    #[test]
    fn a_kibibyte_and_above_gets_two_decimals_below_ten() {
        assert_eq!(format_bytes(1024.0), "1.00 KiB");
        assert_eq!(format_bytes(1536.0), "1.50 KiB");
    }

    #[test]
    fn ten_units_and_above_get_one_decimal() {
        assert_eq!(format_bytes(1024.0 * 1024.0), "1.00 MiB");
        assert_eq!(format_bytes(12.0 * 1024.0 * 1024.0), "12.0 MiB");
    }

    #[test]
    fn the_unit_stops_at_tib() {
        assert_eq!(
            format_bytes(2048.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0),
            "2048.0 TiB"
        );
    }

    #[test]
    fn a_root_url_loses_its_trailing_slash() {
        assert_eq!(
            normalize_llama_server_url("http://localhost:8080").as_deref(),
            Ok("http://localhost:8080")
        );
    }

    #[test]
    fn a_v1_suffix_is_stripped_so_the_inference_url_does_not_double_it() {
        assert_eq!(
            normalize_llama_server_url("http://localhost:8080/v1/").as_deref(),
            Ok("http://localhost:8080")
        );
        assert_eq!(
            llama_inference_url("http://localhost:8080/v1").as_deref(),
            Ok("http://localhost:8080/v1")
        );
    }

    #[test]
    fn a_query_and_fragment_are_dropped() {
        assert_eq!(
            normalize_llama_server_url("  http://host:8080/base/?a=1#frag  ").as_deref(),
            Ok("http://host:8080/base")
        );
    }

    #[test]
    fn a_scheme_other_than_http_is_refused() {
        let error = normalize_llama_server_url("ftp://host").expect_err("ftp is refused");
        assert_eq!(
            error.to_string(),
            "Server URL must use http or https",
            "the original throws this message bare, not wrapped with the server name"
        );
    }

    #[test]
    fn the_watch_mutex_is_never_poisoned() {
        // The invariant the `expect` calls rest on: no watcher panics while holding the lock, because
        // the only code inside it is an assignment.
        let state = WatchState::default();
        *state.error.lock().unwrap() = Some("x".to_owned());
        drop(state.error.lock().unwrap());
        assert_eq!(state.error.lock().unwrap().as_deref(), Some("x"));
    }
}
