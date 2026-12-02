// The bug-report upload: `core/bug-report-upload.ts`'s `uploadBugReport`.
//
// A report goes to the Radius gateway as multipart form data - one part per file
// [`bug_report_files`] names - anonymously or attributed to a Radius account. The original posts
// with `fetch`; here the transport is [`McpFetch`], the same seam every other network call in this
// crate goes through, backed by reqwest in the running host (`dpi_mcp::fetch_reqwest::ReqwestFetch`).
//
// Three layers, each testable without the next:
//
// * [`multipart_body`] - the request bytes for one boundary and file list. Pure.
// * [`parse_upload_response`] - the report id from a status and body, or the failure line the
//   original throws (`Bug report upload failed: <detail>`). Pure.
// * [`upload_bug_report`] - the async POST over a caller-supplied [`McpFetch`].
//
// A caller that needs the [`BugReportUploader`] closure shape (the `/bug` flow takes one) drives
// the future with its runtime handle; that bridge stays with the host, which owns the handle.

use dpi_mcp::http::{HeaderMap, McpFetch, McpHttpRequest};

use crate::core::bug_report::BugReportFile;
use crate::radius::{RADIUS_PROVIDER_ID, get_radius_gateway_url};

/// The boundary the multipart body is built with. Fixed rather than random: the gateway parses
/// either, and a fixed boundary keeps the golden body byte-stable.
pub const MULTIPART_BOUNDARY: &str = "------------------------dpi-bug-report";

/// Builds the multipart body for the upload: one part per file, in the order
/// [`crate::core::bug_report::bug_report_files`] names them.
///
/// Each part carries its `Content-Disposition` name and `Content-Type`, matching what the
/// original's `FormData`/`Blob` pair sends; the closing delimiter ends the body.
#[must_use]
pub fn multipart_body(files: &[BugReportFile]) -> Vec<u8> {
    let mut body = Vec::new();
    for file in files {
        body.extend_from_slice(format!("--{MULTIPART_BOUNDARY}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n",
                file.name, file.name
            )
            .as_bytes(),
        );
        body.extend_from_slice(format!("Content-Type: {}\r\n\r\n", file.content_type).as_bytes());
        body.extend_from_slice(file.data.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{MULTIPART_BOUNDARY}--\r\n").as_bytes());
    body
}

/// The `Content-Type` header for a body [`multipart_body`] built.
#[must_use]
pub fn multipart_content_type() -> String {
    format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}")
}

/// Reads the report id from an upload reply, or the failure the original throws.
///
/// Success is `ok: true` with a string `bug_report.id`; anything else is
/// `Bug report upload failed: <description | error | status>`, which is what the `/bug` flow
/// shows in its retry dialog.
pub fn parse_upload_response(status: u16, body: &str) -> Result<String, String> {
    let json: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let ok = json
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let id = json
        .get("bug_report")
        .and_then(|report| report.get("id"))
        .and_then(serde_json::Value::as_str);
    if (200..300).contains(&status) && ok {
        if let Some(id) = id {
            return Ok(id.to_owned());
        }
    }
    let detail = json
        .get("description")
        .or_else(|| json.get("error"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP {status}"));
    Err(format!("Bug report upload failed: {detail}"))
}

/// Uploads the files to the Radius bug-report endpoint: `POST {gateway}/v1/bug-reports`.
///
/// `token` attributes the report to a Radius account; `None` uploads anonymously, which the
/// original does when no Radius provider is configured. `gateway_url` overrides
/// [`get_radius_gateway_url`] the way the original's options do.
///
/// # Errors
///
/// The transport's own failure, or [`parse_upload_response`]'s refusal.
pub async fn upload_bug_report(
    fetch: &dyn McpFetch,
    files: &[BugReportFile],
    token: Option<&str>,
    gateway_url: Option<&str>,
) -> Result<String, String> {
    let gateway = gateway_url
        .map(str::to_owned)
        .unwrap_or_else(get_radius_gateway_url);
    let url = format!("{gateway}/v1/bug-reports");
    let url =
        url::Url::parse(&url).map_err(|error| format!("Bug report upload failed: {error}"))?;
    let mut headers = HeaderMap::new();
    headers.append("Content-Type", &multipart_content_type());
    if let Some(token) = token {
        headers.append("Authorization", &format!("Bearer {token}"));
    }
    let mut response = fetch
        .fetch(McpHttpRequest {
            method: "POST",
            url,
            headers,
            body: Some(multipart_body(files)),
            signal: None,
        })
        .await
        .map_err(|error| format!("Bug report upload failed: {error}"))?;
    let mut text = Vec::new();
    if let Some(mut body) = response.body.take() {
        while let Some(chunk) = body.recv().await {
            text.extend_from_slice(
                &chunk.map_err(|error| format!("Bug report upload failed: {error}"))?,
            );
        }
    }
    let body = String::from_utf8_lossy(&text);
    parse_upload_response(response.status, &body)
}

/// The bearer token inside a resolved Radius auth: the api key, else the `Bearer` authorization
/// header. `getAuthCredential` in `cli/auth-command.ts`, which both the `/share` and `/bug`
/// flows read before uploading.
#[must_use]
pub fn radius_token_from_auth(auth: &dpi_ai::auth::AuthResult) -> Option<String> {
    if let Some(key) = auth.auth.api_key.as_deref() {
        return Some(key.to_owned());
    }
    let headers = auth.auth.headers.as_ref()?;
    headers.iter().find_map(|(name, value)| {
        if !name.eq_ignore_ascii_case("authorization") {
            return None;
        }
        let value = value.as_deref()?;
        let value = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))?;
        Some(value.to_owned())
    })
}

/// Resolves the Radius credential the uploads attribute to, refreshing OAuth when under five
/// minutes of validity left. `None` means anonymous: the gateway accepts bug reports and
/// artifacts without an account, which is what the original does when no Radius provider is
/// configured.
pub async fn resolve_radius_token(
    runtime: &crate::core::model_runtime::ModelRuntime,
) -> Option<String> {
    let auth = runtime
        .get_auth(
            dpi_ai::auth::AuthTarget::Provider(RADIUS_PROVIDER_ID),
            dpi_ai::auth::AuthResolutionOverrides {
                min_oauth_validity_ms: Some(dpi_ai_core::JsNumber::new(5.0 * 60_000.0)),
                ..Default::default()
            },
        )
        .await
        .ok()??;
    radius_token_from_auth(&auth)
}

/// Runs `task` on a helper thread with its own current-thread runtime and waits for it.
///
/// The `/share` and `/bug` flows run on the UI thread inside the mode's own `block_on`, so
/// awaiting there would be a nested `block_on` (the `ensure_managed_tools` arrangement). The
/// TUI still processes no input while waiting, which is the original's modal loader without
/// its abort arm. `None` when the helper runtime cannot be built.
pub fn with_helper_runtime<T: Send + 'static>(
    task: impl FnOnce(tokio::runtime::Runtime) -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let result = match runtime {
            Ok(runtime) => Some(task(runtime)),
            Err(_) => None,
        };
        let _ = sender.send(result);
    });
    receiver.recv().ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Vec<BugReportFile> {
        vec![
            BugReportFile {
                name: "report.json".to_owned(),
                content_type: "application/json",
                data: "{\"id\":1}\n".to_owned(),
            },
            BugReportFile {
                name: "summary.md".to_owned(),
                content_type: "text/markdown",
                data: "# hi\n".to_owned(),
            },
        ]
    }

    #[test]
    fn the_body_names_every_file_with_its_type() {
        let body = String::from_utf8(multipart_body(&files())).expect("bytes");
        assert!(body.contains("name=\"report.json\"; filename=\"report.json\""));
        assert!(body.contains("Content-Type: application/json"));
        assert!(body.contains("{\"id\":1}\n"));
        assert!(body.contains("name=\"summary.md\""));
        assert!(body.contains("Content-Type: text/markdown"));
        assert!(body.ends_with(&format!("--{MULTIPART_BOUNDARY}--\r\n")));
    }

    #[test]
    fn a_success_reply_yields_the_report_id() {
        let reply = r#"{"ok":true,"bug_report":{"id":"abc-123"}}"#;
        assert_eq!(parse_upload_response(200, reply).as_deref(), Ok("abc-123"));
    }

    #[test]
    fn a_failed_reply_names_the_gateway_detail() {
        let reply = r#"{"ok":false,"error":"too large"}"#;
        assert_eq!(
            parse_upload_response(422, reply).unwrap_err(),
            "Bug report upload failed: too large"
        );
    }

    #[test]
    fn an_empty_reply_falls_back_to_the_status() {
        assert_eq!(
            parse_upload_response(500, "not json").unwrap_err(),
            "Bug report upload failed: HTTP 500"
        );
    }
}
