// `fetch`, for the extension VM.
//
// An extension's JavaScript has no networking of its own: `fetch` is a platform global in Node and
// Bun, and this build's engine is QuickJS, which has none. Two installed extensions call it -
// `dpi-provider-qoder` nine times (its model catalog and OAuth device flow) and `@narumitw/pi-usage`
// (the usage endpoint) - so an extension that loads fine would fail at its first request with
// `fetch is not defined`.
//
// ## What crosses
//
// One blocking call: `__host.fetch(url, initJson)` answers an envelope with the status, the headers
// and the whole body. The blocking shape is the extension thread's own: it is already blocked for the
// duration of a handler, and the pump that settles its promises has nothing to do until the answer
// arrives. A streaming `response.body` reader is therefore not modelled - the body is one buffer - and
// that is recorded rather than hidden, because an extension reading `response.body.getReader()` gets
// the `bodyUsed` guard below instead of a hang.
//
// ## Why the port's own client
//
// `dpi_ai::http::ReqwestClient` is the transport every provider already uses: rustls, the platform root
// store, the same proxy handling. A second client would be a second set of TLS and redirect rules, and
// the two would eventually disagree about a host.
//
// ## AbortSignal
//
// `init.signal` is honoured before the request starts and not during it: a QuickJS value cannot be
// polled from this thread while the request is in flight, so a caller that aborts mid-request sees the
// answer rather than an `AbortError`. `init.timeoutMs` is the deadline that does work mid-flight.
use std::time::Duration;

use dpi_ai::http::{BodyStream, HttpClient as _};
use dpi_ai_core::json::OrderedMap;
use rquickjs::{Ctx, Function, Object, Result as JsResult};
use serde_json::{Value as Json, json};

/// Installs `__host.fetch` on the bridge object.
pub(crate) fn install<'js>(ctx: &Ctx<'js>, host: &Object<'js>) -> JsResult<()> {
    host.set(
        "fetch",
        Function::new(ctx.clone(), |url: String, init: String| -> String {
            fetch_blocking(&url, &init)
        })?,
    )?;
    Ok(())
}

/// One request, answered as the envelope the prelude unwraps.
fn fetch_blocking(url: &str, init: &str) -> String {
    let init: Json = serde_json::from_str(init).unwrap_or(Json::Null);
    if init.get("aborted").and_then(Json::as_bool) == Some(true) {
        return json!({ "ok": false, "aborted": true, "message": "The operation was aborted" })
            .to_string();
    }
    let method = init
        .get("method")
        .and_then(Json::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let body = match init.get("body") {
        Some(Json::String(text)) => text.clone(),
        Some(Json::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let mut headers: OrderedMap<String> = OrderedMap::new();
    if let Some(object) = init.get("headers").and_then(Json::as_object) {
        for (name, value) in object {
            let text = match value {
                Json::String(text) => text.clone(),
                other => other.to_string(),
            };
            headers.insert(name.clone(), text);
        }
    }

    let mut request = dpi_ai::http::HttpRequest::post(url, headers, body);
    request.method = method;
    if let Some(milliseconds) = init.get("timeoutMs").and_then(Json::as_u64) {
        request.timeout = Some(Duration::from_millis(milliseconds));
    }

    // A current-thread runtime per request: the extension's thread is not a tokio thread, and
    // `block_on` on an ambient runtime would panic exactly as the startup lock did.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return json!({ "ok": false, "message": format!("the HTTP runtime could not start: {error}") })
                .to_string();
        }
    };
    let client = dpi_ai::http::ReqwestClient::new();
    let answer = runtime.block_on(async move {
        let response = client.send(request).await?;
        let status = response.status;
        let status_text = response.status_text.clone();
        let mut headers = Vec::new();
        for (name, value) in response.headers.iter() {
            headers.push((name.to_owned(), value.to_owned()));
        }
        let mut body: Vec<u8> = Vec::new();
        let mut stream: BodyStream = response.body;
        while let Some(chunk) = stream.recv().await {
            let bytes: Vec<u8> = chunk?;
            body.extend_from_slice(&bytes);
        }
        Ok::<_, dpi_ai::http::HttpError>((status, status_text, headers, body))
    });

    match answer {
        Ok((status, status_text, headers, body)) => {
            use base64::Engine as _;
            json!({
                "ok": true,
                "status": status,
                "statusText": status_text,
                "headers": headers,
                "bodyBase64": base64::engine::general_purpose::STANDARD.encode(&body),
            })
            .to_string()
        }
        // A transport failure is what `fetch` rejects with, so the prelude turns this into a thrown
        // `TypeError`-shaped error rather than a response.
        Err(error) => json!({ "ok": false, "message": error.message() }).to_string(),
    }
}
