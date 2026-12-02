// The pi.dev catalog overlay: `core/remote-catalog-provider.ts`.
//
// A built-in provider's catalog is a snapshot of what pi shipped. pi.dev publishes newer catalogs, so
// this module adds one on top of a static provider: a persisted entry is restored first, then - when
// the network is allowed and the entry is stale - the catalog is revalidated with its ETag.
//
// Four decisions in it are the reason it is not a loop over models:
//
//   * **A restored entry only counts when it is newer than the model data shipped with dpi.** An
//     older published catalog would *downgrade* the list, which is worse than having none: the
//     client's own catalog knows models the older one has not heard of.
//   * **The freshness window is skipped for an entry without `lastModified`.** Such an entry was
//     written by an older dpi or after a failed first request, and `remoteModels` ignores it - so
//     waiting for the window would leave the overlay empty for four hours.
//   * **A validator is only sent when a cached body backs it.** A `304` whose cached body was empty
//     would blank the overlay, which is the one outcome a revalidation must not produce.
//   * **A transient failure persists the freshness window and keeps the ETag**, so the next refresh
//     revalidates instead of downloading the catalog again - and throws, because the caller's refresh
//     reports it. `fetchWithRetry` has already retried it twice by then: the status is transient, so
//     the reported failure is the third answer.
//
// ## Shape differences from the original
//
//   * **The refresh context is a trait object.** `withRemoteCatalog`'s `refreshModels(context)` is
//     `dpi-ai`'s `RefreshModelsContext`: a stored entry, a generation-checked `publish`, an
//     `allowNetwork` flag, a `force` flag and an abort signal. That type lives in the unported
//     `models.ts` refresh phase, so it is stated here as [`RemoteRefreshContext`]. A caller's
//     provider becomes a [`CatalogOverlay`], whose `refresh` takes that context: the two members a
//     caller can observe - which models the catalog lists, and what a refresh persisted - are
//     unchanged.
//   * **The decoration itself is a pure function.** `withRemoteCatalog` returns a provider whose
//     getters read a mutable `dynamicModels` that `refreshModels` fills; `Provider` here is immutable,
//     so [`with_remote_catalog`] computes the same merge from the store entry once, and the runtime
//     applies it on each rebuild - which is when the original's restore step runs again.
//   * **The HTTP transport is the caller's.** `fetchWithRetry` is ported as
//     `utils::management_http::fetch_with_retry`, which takes a `ManagementFetch`; the request this
//     module builds is [`catalog_request`], so the URL, the `types` parameter and the headers are
//     comparable without a socket.
//   * **`VERSION` is a parameter.** `getPiUserAgent(VERSION)` reads the package's own version, which
//     a library must not read; [`catalog_request`] takes it.
//   * **The catalog parse is `serde_json`'s, not V8's.** A body that is not JSON reports the parser's
//     sentence, as `model_config` does; the shape rules - an array, a `{models: [...]}` object, or a
//     plain object's values - are the original's.

use std::sync::{Arc, Mutex};

use dpi_ai::models_store::ModelsStoreEntry;
use dpi_ai::provider_registry::Provider;
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{AnyModel, ModelType};

use crate::utils::dpi_user_agent::get_dpi_user_agent;
use crate::utils::management_http::{
    FetchRequest, FetchResponse, FetchRetryOptions, ManagementFetch, fetch_with_retry,
};

/// `DEFAULT_CATALOG_BASE_URL`.
pub const DEFAULT_CATALOG_BASE_URL: &str = "https://pi.dev";

/// `REMOTE_CATALOG_ATTEMPT_TIMEOUT_MS`: one attempt's budget.
pub const REMOTE_CATALOG_ATTEMPT_TIMEOUT_MS: u64 = 4_000;

/// `REMOTE_CATALOG_REFRESH_INTERVAL_MS`: how long a completed check stays fresh.
pub const REMOTE_CATALOG_REFRESH_INTERVAL_MS: f64 = 4.0 * 60.0 * 60.0 * 1000.0;

/// `REMOTE_CATALOG_MODEL_TYPES`: the types this client can consume.
///
/// Sent as `?types=` so the server returns the full-type shard instead of the chat-only one served to
/// clients that predate model types. A server that ignores the parameter still returns the chat-only
/// shard, which this client handles unchanged.
pub const REMOTE_CATALOG_MODEL_TYPES: [ModelType; 3] =
    [ModelType::Chat, ModelType::Image, ModelType::Classifier];

/// The `types` query parameter's value, `REMOTE_CATALOG_MODEL_TYPES.join(",")`.
#[must_use]
pub fn catalog_types_parameter() -> String {
    REMOTE_CATALOG_MODEL_TYPES
        .iter()
        .map(|model_type| match model_type {
            ModelType::Chat => "chat",
            ModelType::Image => "image",
            ModelType::Classifier => "classifier",
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `isSupportedModelType`: whether a catalog entry names a type this client reads.
///
/// An entry with no `type` is a chat model, which is what the chat-only shard serves.
#[must_use]
pub fn is_supported_model_type(value: &JsonValue) -> bool {
    match value.get("type") {
        None => true,
        Some(JsonValue::Null) => true,
        Some(JsonValue::String(kind)) => REMOTE_CATALOG_MODEL_TYPES
            .iter()
            .any(|model_type| type_name(*model_type) == kind),
        Some(_) => false,
    }
}

/// The wire name of a model type.
#[must_use]
pub fn type_name(model_type: ModelType) -> &'static str {
    match model_type {
        ModelType::Chat => "chat",
        ModelType::Image => "image",
        ModelType::Classifier => "classifier",
    }
}

/// `getModelType`, as the merge key needs it.
fn any_model_type_name(model: &AnyModel) -> &'static str {
    type_name(model.model_type())
}

/// `mergeModels`: union by `type` + id, later entries winning.
///
/// The key is `type\0id`, so a chat model and an image model with one id are two entries - which is
/// the case the union exists for. A later dynamic entry replaces a baseline one at the baseline's
/// position, as `Map.set` does over an existing key.
#[must_use]
pub fn merge_models(baseline: &[AnyModel], dynamic: &[AnyModel]) -> Vec<AnyModel> {
    let mut merged: Vec<AnyModel> = Vec::with_capacity(baseline.len() + dynamic.len());
    let mut positions: Vec<(String, usize)> = Vec::new();
    for model in baseline.iter().chain(dynamic.iter()) {
        let key = format!("{}\0{}", any_model_type_name(model), model.id());
        match positions.iter().find(|(candidate, _)| *candidate == key) {
            Some((_, index)) => merged[*index] = model.clone(),
            None => {
                positions.push((key, merged.len()));
                merged.push(model.clone());
            }
        }
    }
    merged
}

/// `parseCatalog`: the models of a pi.dev response body.
///
/// Three accepted shapes, in the original's order: a bare array; an object with a `models` array; any
/// other object's values. Each entry must be an object with an `id`, and its `type` must be one this
/// client reads. `provider` is overwritten with the id asked for, because the catalog's own entries
/// name the upstream provider, not dpi's.
///
/// # Errors
///
/// Returns the original's message for a body that is none of the three shapes.
pub fn parse_catalog(provider_id: &str, value: &JsonValue) -> Result<Vec<AnyModel>, String> {
    let entries: Option<&[JsonValue]> = match value {
        JsonValue::Array(items) => Some(items),
        JsonValue::Object(object) => match object.get("models") {
            Some(JsonValue::Array(items)) => Some(items),
            _ => {
                // `Object.values(value)`: every member, which is what an object keyed by model id
                // looks like.
                let values: Vec<JsonValue> =
                    object.iter().map(|(_, value)| value.clone()).collect();
                // The values are owned here, so they are collected once and filtered below.
                return parse_catalog_entries(provider_id, &values);
            }
        },
        _ => None,
    };
    match entries {
        Some(entries) => parse_catalog_entries(provider_id, entries),
        None => Err(format!(
            "Invalid model catalog for provider \"{provider_id}\""
        )),
    }
}

/// `parseCatalog`'s per-entry rules.
fn parse_catalog_entries(
    provider_id: &str,
    entries: &[JsonValue],
) -> Result<Vec<AnyModel>, String> {
    let mut models = Vec::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        if !object.contains_key("id") {
            continue;
        }
        if !is_supported_model_type(entry) {
            continue;
        }
        let mut with_provider = object.clone();
        with_provider.insert("provider", JsonValue::from(provider_id));
        let json = JsonValue::Object(with_provider);
        let value = serde_json::to_value(json).map_err(|error| error.to_string())?;
        let model: AnyModel = serde_json::from_value(value).map_err(|error| {
            format!("Invalid model catalog for provider \"{provider_id}\": {error}")
        })?;
        models.push(model);
    }
    Ok(models)
}

/// `Date.parse` of a `Last-Modified` header, as the millisecond value the store holds.
///
/// `None` is the original's `Number.isNaN(lastModified) ? 0 : lastModified` collapsed into the
/// absence the entry type uses: an unparseable or missing header means "unknown", and an unknown
/// `lastModified` is what `is_newer` treats as never newer.
#[must_use]
pub fn parse_http_date(value: &str) -> Option<f64> {
    parse_http_date_value(value)
}

/// `Date.parse`, as far as a `Last-Modified` header needs it: RFC 1123, RFC 850 and asctime.
///
/// The crate owns no date library and reads no clock here, so the three formats a server actually
/// sends are parsed by hand. A value none of them matches is `None`, which is the original's `NaN`.
fn parse_http_date_value(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    // RFC 1123: `Sun, 06 Nov 1994 08:49:37 GMT`.
    if let Some(rest) = value.split_once(", ").map(|(_, rest)| rest) {
        if let Some(parts) = split_date_time(rest) {
            return Some(parts);
        }
    }
    // asctime: `Sun Nov  6 08:49:37 1994`.
    let fields: Vec<&str> = value.split_whitespace().collect();
    if fields.len() == 5 && MONTHS.contains(&fields[0]) {
        let day: f64 = fields[1].parse().ok()?;
        let (hour, minute, second) = parse_clock(fields[2])?;
        let year: f64 = fields[3].parse().ok()?;
        return epoch_millis(year, month_index(fields[0])?, day, hour, minute, second);
    }
    // RFC 850: `Sunday, 06-Nov-94 08:49:37 GMT`.
    if let Some((_, rest)) = value.split_once(", ") {
        let rest = rest.trim_end_matches(" GMT");
        let mut parts = rest.split_whitespace();
        let date = parts.next()?;
        let clock = parts.next()?;
        let mut date_parts = date.split('-');
        let day: f64 = date_parts.next()?.parse().ok()?;
        let month = month_index(date_parts.next()?)?;
        let year: f64 = date_parts.next()?.parse().ok()?;
        let (hour, minute, second) = parse_clock(clock)?;
        let year = if year < 100.0 { 1900.0 + year } else { year };
        return epoch_millis(year, month, day, hour, minute, second);
    }
    None
}

/// `06 Nov 1994 08:49:37 GMT`'s four fields, as milliseconds.
fn split_date_time(rest: &str) -> Option<f64> {
    let mut parts = rest.split_whitespace();
    let day: f64 = parts.next()?.parse().ok()?;
    let month = month_index(parts.next()?)?;
    let year: f64 = parts.next()?.parse().ok()?;
    let (hour, minute, second) = parse_clock(parts.next()?)?;
    epoch_millis(year, month, day, hour, minute, second)
}

/// `HH:MM:SS` as its three fields.
fn parse_clock(value: &str) -> Option<(f64, f64, f64)> {
    let mut parts = value.split(':');
    let hour: f64 = parts.next()?.parse().ok()?;
    let minute: f64 = parts.next()?.parse().ok()?;
    let second: f64 = parts.next()?.parse().ok()?;
    Some((hour, minute, second))
}

/// The month names a date header may use.
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `Mon` -> `1`.
fn month_index(name: &str) -> Option<f64> {
    MONTHS
        .iter()
        .position(|month| *month == name)
        .map(|index| index as f64 + 1.0)
}

/// `Date.UTC(...)`, with the proleptic Gregorian calendar days-from-civil algorithm.
///
/// `Date.UTC` treats the year as the civil year and normalises an out-of-range day or month, which
/// the arithmetic below does too: the day count is computed from a month index that may run past 12.
fn epoch_millis(
    year: f64,
    month: f64,
    day: f64,
    hour: f64,
    minute: f64,
    second: f64,
) -> Option<f64> {
    if !(year.is_finite() && month.is_finite() && day.is_finite()) {
        return None;
    }
    let mut year = year as i64;
    let mut month = month as i64;
    // `Date.UTC`: months are zero-based and normalise into the year.
    month -= 1;
    year += month.div_euclid(12);
    month = month.rem_euclid(12);
    let days = days_from_civil(year, month + 1, day as i64);
    let millis =
        days as f64 * 86_400_000.0 + hour * 3_600_000.0 + minute * 60_000.0 + second * 1_000.0;
    Some(millis)
}

/// Days since 1970-01-01 for a civil date, `Date.UTC`'s calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The catalog a successful response carried, `readCatalog`'s answer.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadCatalog {
    /// The models, with their provider rewritten to the one asked for.
    pub models: Vec<AnyModel>,
    /// `Last-Modified` in milliseconds, `0` when missing or unparseable.
    pub last_modified: f64,
    /// The response's ETag, verbatim with its quotes.
    pub etag: Option<String>,
}

/// `readCatalog`: a successful response's catalog, its date and its validator.
///
/// # Errors
///
/// Returns the parse failure for a body that is not a catalog.
pub fn read_catalog(
    provider_id: &str,
    _status: u16,
    body: &[u8],
    headers: &[(String, String)],
) -> Result<ReadCatalog, String> {
    let text = String::from_utf8_lossy(body);
    let value = JsonValue::parse(&text).map_err(|error| {
        format!("Invalid model catalog for provider \"{provider_id}\": {error}")
    })?;
    Ok(ReadCatalog {
        models: parse_catalog(provider_id, &value)?,
        last_modified: header_value(headers, "last-modified")
            .and_then(|value| parse_http_date(&value))
            .unwrap_or(0.0),
        etag: header_value(headers, "etag"),
    })
}

/// One response header, matched case-insensitively as HTTP requires.
///
/// [`FetchResponse`] in this crate models a status and a body only, so a caller that has the headers
/// passes them here; a transport that cannot expose them answers `&[]` and the entry records no
/// validator, which makes the next refresh re-download rather than revalidate.
#[must_use]
pub fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// `isNewer`: whether a published catalog is newer than the model data shipped with dpi.
///
/// An unknown local generation counts as older than anything, because a client that cannot say when
/// its own data was generated should prefer the published catalog.
#[must_use]
pub fn is_newer(last_modified: Option<f64>, local_generated_at: Option<f64>) -> bool {
    match local_generated_at {
        None => true,
        Some(local) => last_modified.is_some_and(|last_modified| last_modified > local),
    }
}

/// `remoteModels`: the stored models when the entry is newer than the local data.
#[must_use]
pub fn remote_models(
    entry: Option<&ModelsStoreEntry>,
    local_generated_at: Option<f64>,
) -> Vec<AnyModel> {
    match entry {
        Some(entry) if is_newer(entry.last_modified, local_generated_at) => entry.models.clone(),
        _ => Vec::new(),
    }
}

/// The models one provider's stored catalog contributes, `remoteModels(stored, local).filter(...)`.
///
/// The filter is the original's `model.provider === provider.id`, which is what keeps a store that
/// holds another provider's models (a hand-written file, or an entry restored under the wrong key)
/// from leaking them into this catalog.
fn restored_models(
    provider: &Provider,
    stored: Option<&ModelsStoreEntry>,
    local_generated_at: Option<f64>,
) -> Vec<AnyModel> {
    remote_models(stored, local_generated_at)
        .into_iter()
        .filter(|model| model.provider().as_str() == provider.id)
        .collect()
}

/// `withRemoteCatalog`, as a decoration: `provider` with the catalog a store entry adds.
///
/// The original's decoration keeps the restored models in a `dynamicModels` list and answers
/// `mergeModels(provider.getModels(), dynamic chat)` from `getModels` and
/// `mergeModels(provider.getAllModels(), dynamic)` from `getAllModels`. This computes that merge once
/// and hands it to [`Provider::with_models`]: filtering a merged all-types list to chat gives the
/// same order as merging the two chat lists, because both merges keep a baseline position and append
/// what is new in the dynamic list's order, and the chat filter preserves that order.
///
/// An entry that is missing, that names another provider, or that is not newer than
/// `local_generated_at` contributes nothing, and the provider is returned as it was - which is what
/// the original's getters answer in that case (`mergeModels(list, [])`).
#[must_use]
pub fn with_remote_catalog(
    provider: &Arc<Provider>,
    stored: Option<&ModelsStoreEntry>,
    local_generated_at: Option<f64>,
) -> Arc<Provider> {
    let restored = restored_models(provider, stored, local_generated_at);
    if restored.is_empty() {
        return Arc::clone(provider);
    }
    Arc::new(provider.with_models(merge_models(&provider.all_models(), &restored)))
}

/// `withPersonalizedCatalog`, as a decoration: a saved personalized list replaces the catalog.
///
/// The personalized overlay's restore step reads `context.stored.models` **without** an `isNewer`
/// check - the saved entry is the personalized list itself, not a published catalog - and its two
/// getters answer that list while it is non-empty and the provider's own models otherwise. This is
/// that rule, so a store entry is enough to reproduce the list a previous refresh would have saved.
///
/// The network half is not ported: `personalizeOpenRouterCatalog` (OpenRouter's API filtered by the
/// user's key) has no port in `dpi-ai`, so nothing here can produce such an entry. Only the restore
/// half is a pure function of a store entry, which is why only it is applied.
#[must_use]
pub fn with_personalized_catalog(
    provider: &Arc<Provider>,
    stored: Option<&ModelsStoreEntry>,
) -> Arc<Provider> {
    let saved: Vec<AnyModel> = stored
        .map(|entry| entry.models.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|model| model.provider().as_str() == provider.id)
        .collect();
    if saved.is_empty() {
        return Arc::clone(provider);
    }
    Arc::new(provider.with_models(saved))
}

/// The URL one catalog request asks for, `/api/models/providers/<id>?types=chat,image,classifier`.
///
/// `encodeURIComponent(providerId)`: every character outside the unreserved set is percent-encoded,
/// which is what makes a provider id with a slash or a space a valid path segment.
#[must_use]
pub fn catalog_url(provider_id: &str, catalog_base_url: &str) -> String {
    let base = catalog_base_url.trim_end_matches('/');
    format!(
        "{base}/api/models/providers/{}?types={}",
        encode_uri_component(provider_id),
        catalog_types_parameter()
    )
}

/// `encodeURIComponent`: the unreserved set passes, everything else is UTF-8 percent-encoded.
#[must_use]
pub fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => encoded.push(char::from(byte)),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// `requestCatalog`, as the request a transport sends.
///
/// The headers are the original's three, in its order: `accept`, `User-Agent` and, when a validator
/// was cached, `if-none-match`. A validator is the ETag verbatim, quotes included - re-quoting it
/// would never match.
#[must_use]
pub fn catalog_request(
    provider_id: &str,
    catalog_base_url: &str,
    version: &str,
    validator: Option<&str>,
) -> FetchRequest {
    let mut headers = vec![
        ("accept".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), get_dpi_user_agent(version, None)),
    ];
    if let Some(validator) = validator {
        headers.push(("if-none-match".to_owned(), validator.to_owned()));
    }
    FetchRequest {
        url: catalog_url(provider_id, catalog_base_url),
        headers,
    }
}

/// The retry policy a catalog request runs under: one attempt, four seconds.
#[must_use]
pub fn catalog_retry_options() -> FetchRetryOptions {
    FetchRetryOptions {
        attempt_timeout_ms: Some(REMOTE_CATALOG_ATTEMPT_TIMEOUT_MS),
        ..FetchRetryOptions::default()
    }
}

/// `ModelsPublication.update`: a synchronous state change a provider's refresh publishes.
///
/// The original's `publish({ update })` runs `update` only after the persistence mutation succeeded
/// and the generation still matches; [`RemoteRefreshContext::publish_update`] and
/// [`RemoteRefreshContext::publish_persist`] state the two halves, and a caller sequences them the
/// way `publish` does.
pub type CatalogUpdate = Arc<dyn Fn(&mut Vec<AnyModel>) + Send + Sync>;

/// `RefreshModelsContext`, as this module reads it.
///
/// The original's context carries `credential`, `stored`, `publish`, `allowNetwork`, `force`,
/// `signal` and `baseUrl`; a catalog served by pi.dev ignores the credential, which is why
/// `refreshModelsAuth: "configured"` exists. This states the five members the two overlays read, plus
/// the two halves of `publish` as methods so a test can script the persistence it observes.
#[async_trait::async_trait]
pub trait RemoteRefreshContext: Send + Sync {
    /// `context.stored`: the entry the store holds for this provider.
    fn stored(&self) -> Option<ModelsStoreEntry>;
    /// `context.allowNetwork`: whether the network phase may run.
    fn allow_network(&self) -> bool;
    /// `context.force`: whether the freshness window is bypassed.
    fn force(&self) -> bool;
    /// `context.signal.aborted`.
    fn aborted(&self) -> bool;
    /// `context.publish({ persist })`'s persistence half.
    ///
    /// Returns whether the publication was accepted: a superseded generation answers `false`, and the
    /// original's `refreshModels` then stops without touching its in-memory list.
    async fn publish_persist(&self, entry: &ModelsStoreEntry) -> bool;
    /// `context.publish({ update })`'s synchronous half.
    fn publish_update(&self, models: &[AnyModel]);
}

/// One catalog overlay: a provider plus the models a remote catalog added.
///
/// The dynamic list is behind a mutex because `publish` mutates it from the refresh while a caller
/// lists models; the original keeps it in a closure over a `let` binding, and a Rust closure would
/// need the same interior mutability to be callable through `&self`.
pub struct CatalogOverlay {
    /// The provider being decorated, unchanged apart from its model list.
    pub provider: Arc<Provider>,
    /// The models a restored or fetched catalog contributed.
    models: Mutex<Vec<AnyModel>>,
    /// The base URL catalogs are fetched from.
    pub catalog_base_url: String,
    /// When the shipped model data was generated, which decides whether a catalog is newer.
    pub local_generated_at: Option<f64>,
    /// The version the `User-Agent` carries.
    pub version: String,
    /// The transport.
    pub transport: Arc<dyn ManagementFetch>,
    /// The clock, as milliseconds since the epoch. `None` reads the host clock.
    pub now_ms: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
}

impl std::fmt::Debug for CatalogOverlay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CatalogOverlay")
            .field("provider", &self.provider.id)
            .field("catalog_base_url", &self.catalog_base_url)
            .field("local_generated_at", &self.local_generated_at)
            .finish_non_exhaustive()
    }
}

impl CatalogOverlay {
    /// An overlay over `provider` that fetches through `transport`.
    #[must_use]
    pub fn new(
        provider: Arc<Provider>,
        transport: Arc<dyn ManagementFetch>,
        catalog_base_url: Option<&str>,
        local_generated_at: Option<f64>,
        version: &str,
    ) -> Self {
        Self {
            provider,
            models: Mutex::new(Vec::new()),
            catalog_base_url: catalog_base_url
                .unwrap_or(DEFAULT_CATALOG_BASE_URL)
                .to_owned(),
            local_generated_at,
            version: version.to_owned(),
            transport,
            now_ms: None,
        }
    }

    /// Uses `now_ms` instead of the host clock, so a freshness window is testable.
    #[must_use]
    pub fn with_clock(mut self, now_ms: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        self.now_ms = Some(now_ms);
        self
    }

    /// `Date.now()`, through the injected clock when there is one.
    fn now(&self) -> f64 {
        match &self.now_ms {
            Some(clock) => clock(),
            None => host_now_ms(),
        }
    }

    /// The dynamic models this overlay currently holds, `dynamicModels` as a caller sees them.
    #[must_use]
    pub fn dynamic_models(&self) -> Vec<AnyModel> {
        self.models.lock().expect("catalog overlay lock").clone()
    }

    /// `getModels`: the provider's chat models plus the dynamic chat models.
    #[must_use]
    pub fn models(&self) -> Vec<AnyModel> {
        let dynamic: Vec<AnyModel> = self
            .dynamic_models()
            .into_iter()
            .filter(|model| model.model_type() == ModelType::Chat)
            .collect();
        merge_models(&self.provider.models(), &dynamic)
    }

    /// `getAllModels`: every type from both lists.
    #[must_use]
    pub fn all_models(&self) -> Vec<AnyModel> {
        merge_models(&self.provider.all_models(), &self.dynamic_models())
    }

    /// `refreshModels`: restore the persisted overlay, then revalidate it when stale.
    ///
    /// The five steps are the original's, in order, and the order is what the ETag rules depend on:
    /// restore and publish, stop when the network is not allowed, stop inside the freshness window,
    /// revalidate when a cached body backs the validator, then handle `304`, `404`/`501`, another
    /// failure and a success.
    ///
    /// # Errors
    ///
    /// Returns the message the original throws for a failed request, after persisting the freshness
    /// window so the next refresh revalidates rather than re-downloading.
    pub async fn refresh(&self, context: &dyn RemoteRefreshContext) -> Result<(), String> {
        let stored = context.stored();
        let restored: Vec<AnyModel> = remote_models(stored.as_ref(), self.local_generated_at)
            .into_iter()
            .filter(|model| model.provider().as_str() == self.provider.id)
            .collect();
        *self.models.lock().expect("catalog overlay lock") = restored.clone();
        // The restore step publishes only `update`: the entry the store already holds is what it
        // restored from, so there is nothing to persist and nothing that can be rejected.
        context.publish_update(&restored);
        if !context.allow_network() || context.aborted() {
            return Ok(());
        }
        if !context.force()
            && stored.as_ref().is_some_and(|stored| {
                stored.checked_at.is_some()
                    && stored.last_modified.is_some()
                    && self.now() - stored.checked_at.unwrap_or_default()
                        < REMOTE_CATALOG_REFRESH_INTERVAL_MS
            })
        {
            return Ok(());
        }

        // Only revalidate when a cached body backs the validator, so a 304 can never blank the
        // overlay.
        let validator = stored
            .as_ref()
            .filter(|stored| !stored.models.is_empty())
            .and_then(|stored| stored.etag.clone());
        let request = catalog_request(
            &self.provider.id,
            &self.catalog_base_url,
            &self.version,
            validator.as_deref(),
        );
        let response: FetchResponse = fetch_with_retry(
            self.transport.as_ref(),
            &request,
            &catalog_retry_options(),
            None,
        )
        .await
        .map_err(|error| {
            format!(
                "Model catalog request failed for {}: {error}",
                self.provider.id
            )
        })?;
        if context.aborted() {
            return Ok(());
        }
        let checked_at = self.now();
        if response.status == 304
            && let Some(stored) = stored.as_ref()
        {
            let mut entry = stored.clone();
            entry.checked_at = Some(checked_at);
            context.publish_persist(&entry).await;
            return Ok(());
        }
        if response.status == 404 || response.status == 501 {
            let mut entry = stored.clone().unwrap_or(ModelsStoreEntry {
                models: Vec::new(),
                last_modified: None,
                checked_at: None,
                etag: None,
            });
            entry.checked_at = Some(checked_at);
            entry.last_modified = Some(0.0);
            entry.etag = None;
            context.publish_persist(&entry).await;
            return Ok(());
        }
        if !response.is_ok() {
            // Transient failure: the cached body and its validator stay valid, so the freshness
            // window moves and the next refresh revalidates instead of downloading again.
            let mut entry = stored.clone().unwrap_or(ModelsStoreEntry {
                models: Vec::new(),
                last_modified: None,
                checked_at: None,
                etag: None,
            });
            entry.checked_at = Some(checked_at);
            context.publish_persist(&entry).await;
            return Err(format!(
                "Model catalog request failed for {}: {}",
                self.provider.id, response.status
            ));
        }
        let catalog = read_catalog(&self.provider.id, response.status, &response.body, &[])?;
        if context.aborted() {
            return Ok(());
        }
        let entry = ModelsStoreEntry {
            models: catalog.models.clone(),
            last_modified: Some(catalog.last_modified),
            checked_at: Some(checked_at),
            etag: catalog.etag.clone(),
        };
        let published = remote_models(Some(&entry), self.local_generated_at);
        if !context.publish_persist(&entry).await {
            return Ok(());
        }
        *self.models.lock().expect("catalog overlay lock") = published.clone();
        context.publish_update(&published);
        Ok(())
    }
}

/// `host_now_ms`: `Date.now()`, read at the call site by a caller that has no clock to inject.
#[must_use]
pub fn host_now_ms() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_millis() as f64)
}

/// `PersonalizeCatalog`: replaces the catalog with a credential-specific model list.
pub type PersonalizeCatalog =
    Arc<dyn Fn(Vec<AnyModel>, &dyn RemoteRefreshContext) -> Vec<AnyModel> + Send + Sync>;

/// A personalized overlay: the saved list replaces the catalog, including offline.
///
/// The differences from [`CatalogOverlay`], each of which is why this is a second type rather than a
/// flag: the saved entry holds the **personalized** list, the refresh interval and the ETag are not
/// used, and an empty saved list falls back to the built-in models. `404`/`501` is not an error here -
/// it means the catalog has no entry for this provider, so the personalized list is the built-in
/// models.
pub struct PersonalizedOverlay {
    /// The provider being decorated.
    pub provider: Arc<Provider>,
    /// The saved personalized list, empty until a refresh lands or a restore finds one.
    models: Mutex<Vec<AnyModel>>,
    /// The personalization.
    personalizer: PersonalizeCatalog,
    /// The base URL catalogs are fetched from.
    pub catalog_base_url: String,
    /// When the shipped model data was generated.
    pub local_generated_at: Option<f64>,
    /// The version the `User-Agent` carries.
    pub version: String,
    /// The transport.
    pub transport: Arc<dyn ManagementFetch>,
    /// The clock, as milliseconds since the epoch.
    pub now_ms: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
}

impl std::fmt::Debug for PersonalizedOverlay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PersonalizedOverlay")
            .field("provider", &self.provider.id)
            .finish_non_exhaustive()
    }
}

impl PersonalizedOverlay {
    /// An overlay over `provider`, personalized by `personalizer`.
    #[must_use]
    pub fn new(
        provider: Arc<Provider>,
        personalizer: PersonalizeCatalog,
        transport: Arc<dyn ManagementFetch>,
        catalog_base_url: Option<&str>,
        local_generated_at: Option<f64>,
        version: &str,
    ) -> Self {
        Self {
            provider,
            models: Mutex::new(Vec::new()),
            personalizer,
            catalog_base_url: catalog_base_url
                .unwrap_or(DEFAULT_CATALOG_BASE_URL)
                .to_owned(),
            local_generated_at,
            version: version.to_owned(),
            transport,
            now_ms: None,
        }
    }

    /// Uses `now_ms` instead of the host clock.
    #[must_use]
    pub fn with_clock(mut self, now_ms: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        self.now_ms = Some(now_ms);
        self
    }

    fn now(&self) -> f64 {
        match &self.now_ms {
            Some(clock) => clock(),
            None => host_now_ms(),
        }
    }

    /// The saved personalized list, `personalModels` as a caller sees it.
    #[must_use]
    pub fn personal_models(&self) -> Vec<AnyModel> {
        self.models
            .lock()
            .expect("personalized overlay lock")
            .clone()
    }

    /// The built-in catalog, `provider.getAllModels?.() ?? provider.getModels()`.
    fn builtin_models(&self) -> Vec<AnyModel> {
        self.provider.all_models().to_vec()
    }

    /// `getAllModels`: the personalized list when there is one, the built-in list otherwise.
    #[must_use]
    pub fn all_models(&self) -> Vec<AnyModel> {
        let personal = self.personal_models();
        if personal.is_empty() {
            self.builtin_models()
        } else {
            personal
        }
    }

    /// `getModels`: the chat models of [`Self::all_models`].
    #[must_use]
    pub fn models(&self) -> Vec<AnyModel> {
        self.all_models()
            .into_iter()
            .filter(|model| model.model_type() == ModelType::Chat)
            .collect()
    }

    /// `refreshModels`: restore the saved list, then personalize a fresh catalog.
    ///
    /// # Errors
    ///
    /// Returns the message the original throws for a failed request. A `404`/`501` is not a failure:
    /// it means the catalog has no shard for this provider.
    pub async fn refresh(&self, context: &dyn RemoteRefreshContext) -> Result<(), String> {
        let restored: Vec<AnyModel> = context
            .stored()
            .map(|stored| stored.models)
            .unwrap_or_default()
            .into_iter()
            .filter(|model| model.provider().as_str() == self.provider.id)
            .collect();
        *self.models.lock().expect("personalized overlay lock") = restored.clone();
        context.publish_update(&restored);
        if !context.allow_network() || context.aborted() {
            return Ok(());
        }
        let request = catalog_request(
            &self.provider.id,
            &self.catalog_base_url,
            &self.version,
            None,
        );
        let response = fetch_with_retry(
            self.transport.as_ref(),
            &request,
            &catalog_retry_options(),
            None,
        )
        .await
        .map_err(|error| {
            format!(
                "Model catalog request failed for {}: {error}",
                self.provider.id
            )
        })?;
        if context.aborted() {
            return Ok(());
        }
        let mut remote: Vec<AnyModel> = Vec::new();
        if response.status != 404 && response.status != 501 {
            if !response.is_ok() {
                return Err(format!(
                    "Model catalog request failed for {}: {}",
                    self.provider.id, response.status
                ));
            }
            let catalog = read_catalog(&self.provider.id, response.status, &response.body, &[])?;
            if is_newer(Some(catalog.last_modified), self.local_generated_at) {
                remote = catalog.models;
            }
        }
        let personalized =
            (self.personalizer)(merge_models(&self.builtin_models(), &remote), context);
        if context.aborted() {
            return Ok(());
        }
        let entry = ModelsStoreEntry {
            models: personalized.clone(),
            last_modified: None,
            checked_at: Some(self.now()),
            etag: None,
        };
        if !context.publish_persist(&entry).await {
            return Ok(());
        }
        *self.models.lock().expect("personalized overlay lock") = personalized.clone();
        context.publish_update(&personalized);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_types_parameter_lists_three_types_in_order() {
        assert_eq!(catalog_types_parameter(), "chat,image,classifier");
    }

    #[test]
    fn the_url_percent_encodes_the_provider_id() {
        assert_eq!(
            catalog_url("local/my provider", "https://pi.dev/"),
            "https://pi.dev/api/models/providers/local%2Fmy%20provider?types=chat,image,classifier"
        );
    }

    #[test]
    fn an_entry_without_a_type_is_a_chat_model() {
        let value = JsonValue::parse(r#"{"id":"m"}"#).unwrap();
        assert!(is_supported_model_type(&value));
        let value = JsonValue::parse(r#"{"id":"m","type":"image"}"#).unwrap();
        assert!(is_supported_model_type(&value));
        let value = JsonValue::parse(r#"{"id":"m","type":"video"}"#).unwrap();
        assert!(!is_supported_model_type(&value));
    }

    #[test]
    fn an_rfc_1123_date_parses_to_its_milliseconds() {
        // 1994-11-06T08:49:37Z, which is 784111777000.
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777_000.0)
        );
    }

    #[test]
    fn an_unparseable_date_is_absent() {
        assert_eq!(parse_http_date(""), None);
        assert_eq!(parse_http_date("not a date"), None);
    }

    #[test]
    fn an_unknown_local_generation_prefers_the_catalog() {
        assert!(is_newer(Some(1.0), None));
        assert!(is_newer(Some(2.0), Some(1.0)));
        assert!(!is_newer(Some(1.0), Some(1.0)));
        assert!(!is_newer(None, Some(1.0)));
    }

    #[test]
    fn a_merge_unions_by_type_and_id_with_the_later_entry_winning() {
        let baseline = parse_catalog_entries(
            "p",
            &[JsonValue::parse(
                r#"{"id":"a","name":"A","api":"anthropic-messages","baseUrl":"u","input":["text"],
                    "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":false,
                    "contextWindow":1,"maxTokens":1}"#,
            )
            .unwrap()],
        )
        .unwrap();
        let dynamic = parse_catalog_entries(
            "p",
            &[JsonValue::parse(
                r#"{"id":"a","name":"A2","api":"anthropic-messages","baseUrl":"u","input":["text"],
                    "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":false,
                    "contextWindow":1,"maxTokens":1}"#,
            )
            .unwrap()],
        )
        .unwrap();
        let merged = merge_models(&baseline, &dynamic);
        assert_eq!(merged.len(), 1, "one id, one entry");
        assert_eq!(merged[0].id(), "a");
        assert_eq!(
            match &merged[0] {
                AnyModel::Chat(chat) => chat.name.as_str(),
                _ => panic!("a chat model"),
            },
            "A2",
            "the later entry wins"
        );
    }

    #[test]
    fn a_body_that_is_none_of_the_three_shapes_is_refused() {
        let value = JsonValue::parse("\"nope\"").unwrap();
        assert_eq!(
            parse_catalog("p", &value),
            Err("Invalid model catalog for provider \"p\"".to_owned())
        );
    }

    #[test]
    fn a_plain_object_is_read_as_its_values() {
        let value = JsonValue::parse(
            r#"{"a":{"id":"a","name":"A","api":"anthropic-messages","baseUrl":"u","input":["text"],
                 "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":false,
                 "contextWindow":1,"maxTokens":1}}"#,
        )
        .unwrap();
        let models = parse_catalog("p", &value).expect("a keyed object is a catalog");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].provider().as_str(), "p");
    }

    /// A scripted transport: one answer per call, in order.
    struct Scripted {
        answers:
            std::sync::Mutex<Vec<Result<FetchResponse, crate::utils::management_http::FetchError>>>,
        requests: std::sync::Mutex<Vec<FetchRequest>>,
    }

    impl Scripted {
        fn new(
            answers: Vec<Result<FetchResponse, crate::utils::management_http::FetchError>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                answers: std::sync::Mutex::new(answers),
                requests: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> usize {
            self.requests.lock().expect("requests").len()
        }

        fn requests(&self) -> Vec<FetchRequest> {
            self.requests.lock().expect("requests").clone()
        }
    }

    impl ManagementFetch for Scripted {
        fn fetch(
            &self,
            request: &FetchRequest,
            _attempt_timeout: Option<u64>,
        ) -> crate::utils::management_http::FetchFuture<'_> {
            self.requests
                .lock()
                .expect("requests")
                .push(request.clone());
            let answer = {
                let mut answers = self.answers.lock().expect("answers");
                if answers.is_empty() {
                    Err(crate::utils::management_http::FetchError::Transport(
                        "the script ran out".to_owned(),
                    ))
                } else {
                    answers.remove(0)
                }
            };
            Box::pin(async move { answer })
        }
    }

    /// The refresh context, with the two members a test scripts.
    struct Context {
        stored: Option<ModelsStoreEntry>,
        allow_network: bool,
        force: bool,
        persisted: std::sync::Mutex<Vec<ModelsStoreEntry>>,
        updates: std::sync::Mutex<Vec<Vec<AnyModel>>>,
    }

    impl Context {
        fn new(stored: Option<ModelsStoreEntry>) -> Arc<Self> {
            Arc::new(Self {
                stored,
                allow_network: true,
                force: false,
                persisted: std::sync::Mutex::new(Vec::new()),
                updates: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn persisted(&self) -> Vec<ModelsStoreEntry> {
            self.persisted.lock().expect("persisted").clone()
        }
    }

    #[async_trait::async_trait]
    impl RemoteRefreshContext for Context {
        fn stored(&self) -> Option<ModelsStoreEntry> {
            self.stored.clone()
        }

        fn allow_network(&self) -> bool {
            self.allow_network
        }

        fn force(&self) -> bool {
            self.force
        }

        fn aborted(&self) -> bool {
            false
        }

        async fn publish_persist(&self, entry: &ModelsStoreEntry) -> bool {
            self.persisted
                .lock()
                .expect("persisted")
                .push(entry.clone());
            true
        }

        fn publish_update(&self, models: &[AnyModel]) {
            self.updates.lock().expect("updates").push(models.to_vec());
        }
    }

    fn catalog_model(id: &str) -> AnyModel {
        let text = format!(
            r#"{{"id":"{id}","name":"{id}","api":"anthropic-messages","provider":"p",
                "baseUrl":"https://pi.dev/v1","input":["text"],"reasoning":false,
                "cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},
                "contextWindow":1000,"maxTokens":100}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("a catalog model"))
    }

    fn base_provider() -> Arc<Provider> {
        use dpi_ai::provider_registry::{
            ApiImplementations, CreateProviderOptions, ProviderStreams,
        };
        let member: dpi_ai::provider_registry::StreamMember = Arc::new(|_, _, _| {
            let (sender, stream) = dpi_ai_core::stream::AssistantMessageEventStream::new(
                dpi_ai_core::stream::StreamTiming::frozen(),
            );
            sender.end(None);
            stream
        });
        Arc::new(
            Provider::create(CreateProviderOptions {
                id: "p".to_owned(),
                name: None,
                models: vec![catalog_model("builtin")],
                auth: dpi_ai::auth::ProviderAuth::default(),
                api: ApiImplementations::Single(Arc::new(ProviderStreams {
                    stream: Arc::clone(&member),
                    stream_simple: member,
                })),
                classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
            })
            .expect("a provider"),
        )
    }

    /// `withRemoteCatalog`'s request: the URL, the `types` parameter and three headers in order.
    #[test]
    fn the_catalog_request_carries_the_types_parameter_and_a_validator() {
        let request = catalog_request("p", DEFAULT_CATALOG_BASE_URL, "1.2.3", Some("\"v1\""));
        assert_eq!(
            request.url,
            "https://pi.dev/api/models/providers/p?types=chat,image,classifier"
        );
        let names: Vec<&str> = request
            .headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, vec!["accept", "User-Agent", "if-none-match"]);
        assert_eq!(request.headers[2].1, "\"v1\"", "the ETag is sent verbatim");
    }

    /// The freshness window: a recent `checkedAt` with a `lastModified` skips the request; one without
    /// `lastModified` always refetches, because `remoteModels` ignores such an entry.
    #[tokio::test]
    async fn a_fresh_entry_is_not_requested_but_an_entry_without_a_date_always_is() {
        let transport = Scripted::new(vec![]);
        let overlay = CatalogOverlay::new(base_provider(), transport.clone(), None, None, "1.2.3")
            .with_clock(Arc::new(|| 1_000_000.0));

        let fresh = ModelsStoreEntry {
            models: vec![catalog_model("remote")],
            last_modified: Some(500_000.0),
            checked_at: Some(999_000.0),
            etag: Some("\"v1\"".to_owned()),
        };
        let context = Context::new(Some(fresh.clone()));
        overlay.refresh(context.as_ref()).await.expect("no request");
        assert_eq!(transport.calls(), 0, "a fresh entry is not requested");

        let undated = ModelsStoreEntry {
            models: Vec::new(),
            last_modified: None,
            checked_at: Some(999_000.0),
            etag: None,
        };
        let transport = Scripted::new(vec![Ok(FetchResponse {
            status: 304,
            body: Vec::new(),
        })]);
        let overlay = CatalogOverlay::new(base_provider(), transport.clone(), None, None, "1.2.3")
            .with_clock(Arc::new(|| 1_000_000.0));
        let context = Context::new(Some(undated));
        overlay
            .refresh(context.as_ref())
            .await
            .expect("a 304 is fine");
        assert_eq!(
            transport.calls(),
            1,
            "an entry with no lastModified is refetched even inside the window"
        );
    }

    /// No validator without a cached body: a `304` whose overlay was empty would blank the catalog.
    #[tokio::test]
    async fn a_validator_is_only_sent_when_a_cached_body_backs_it() {
        let transport = Scripted::new(vec![Ok(FetchResponse {
            status: 304,
            body: Vec::new(),
        })]);
        let overlay = CatalogOverlay::new(base_provider(), transport.clone(), None, None, "1.2.3")
            .with_clock(Arc::new(|| 1_000_000.0));
        let empty_body = ModelsStoreEntry {
            models: Vec::new(),
            last_modified: Some(1.0),
            checked_at: None,
            etag: Some("\"v1\"".to_owned()),
        };
        overlay
            .refresh(Context::new(Some(empty_body)).as_ref())
            .await
            .expect("a 304 is fine");
        let request = transport.requests().remove(0);
        assert!(
            !request
                .headers
                .iter()
                .any(|(name, _)| name == "if-none-match"),
            "an entry with no cached models sends no validator"
        );
    }

    /// A `404` records a cleared entry; another failure keeps the ETag and reports the status.
    #[tokio::test]
    async fn a_404_clears_the_entry_and_a_500_keeps_the_validator() {
        let stored = ModelsStoreEntry {
            models: vec![catalog_model("remote")],
            last_modified: Some(1.0),
            checked_at: None,
            etag: Some("\"v1\"".to_owned()),
        };
        let transport = Scripted::new(vec![Ok(FetchResponse {
            status: 404,
            body: Vec::new(),
        })]);
        let overlay = CatalogOverlay::new(base_provider(), transport, None, None, "1.2.3")
            .with_clock(Arc::new(|| 1_000_000.0));
        let context = Context::new(Some(stored.clone()));
        overlay
            .refresh(context.as_ref())
            .await
            .expect("a 404 is fine");
        let entry = context.persisted().remove(0);
        assert_eq!(entry.last_modified, Some(0.0), "a 404 records a zero date");
        assert!(entry.etag.is_none(), "a 404 drops the validator");

        // A 500 is a transient status, so the retry policy asks twice more before reporting it.
        let transport = Scripted::new(vec![
            Ok(FetchResponse {
                status: 500,
                body: Vec::new(),
            }),
            Ok(FetchResponse {
                status: 500,
                body: Vec::new(),
            }),
            Ok(FetchResponse {
                status: 500,
                body: Vec::new(),
            }),
        ]);
        let overlay = CatalogOverlay::new(base_provider(), transport, None, None, "1.2.3")
            .with_clock(Arc::new(|| 1_000_000.0));
        let context = Context::new(Some(stored));
        let error = overlay
            .refresh(context.as_ref())
            .await
            .expect_err("a 500 is reported");
        assert_eq!(error, "Model catalog request failed for p: 500");
        let entry = context.persisted().remove(0);
        assert_eq!(
            entry.etag.as_deref(),
            Some("\"v1\""),
            "a transient failure keeps the validator"
        );
    }

    /// A `200` whose catalog is older than the shipped data is persisted but not published.
    #[tokio::test]
    async fn an_older_published_catalog_is_persisted_but_publishes_no_models() {
        let body =
            br#"{"models":[{"id":"old","name":"Old","api":"anthropic-messages","provider":"p",
            "baseUrl":"https://pi.dev/v1","input":["text"],"reasoning":false,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
            "contextWindow":1,"maxTokens":1}]}"#
                .to_vec();
        let transport = Scripted::new(vec![Ok(FetchResponse { status: 200, body })]);
        // A local generation far in the future: the response has no `Last-Modified`, so its date is
        // `0` and can never be newer.
        let overlay = CatalogOverlay::new(base_provider(), transport, None, Some(1.0), "1.2.3")
            .with_clock(Arc::new(|| 1_000_000.0));
        let context = Context::new(None);
        overlay
            .refresh(context.as_ref())
            .await
            .expect("a 200 parses");
        assert_eq!(context.persisted().len(), 1, "the entry is persisted");
        let published = context
            .updates
            .lock()
            .expect("updates")
            .last()
            .cloned()
            .expect("an update");
        assert!(
            published.is_empty(),
            "a catalog older than the shipped data contributes nothing"
        );
        assert!(
            overlay.models().iter().any(|model| model.id() == "builtin"),
            "the built-in catalog is still listed"
        );
    }
}
