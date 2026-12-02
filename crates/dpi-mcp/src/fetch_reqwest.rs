// A `McpFetch` backed by reqwest, in the `http` feature.
//
// The transport talks to `fetch` as a trait, so this is one implementation among many: an application
// behind a proxy, on Cloudflare Workers, or with its own TLS setup implements the trait itself. This
// one exists so the crate is usable out of the box, with the platform's trust store rather than a
// bundled CA list (a bundled list goes stale and cannot see an enterprise root).

use std::sync::Arc;

use crate::error::McpError;
use crate::http::{BodyStream, HeaderMap, McpFetch, McpHttpRequest, McpHttpResponse};

/// A reqwest client, shared by however many transports an application creates.
#[derive(Clone)]
pub struct ReqwestFetch {
    client: reqwest::Client,
}

impl Default for ReqwestFetch {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestFetch {
    /// A client with the platform's TLS roots.
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .build()
                .expect("a reqwest client builds"),
        }
    }

    /// A fetcher around an already-configured client, for a caller that sets proxies or timeouts.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }

    /// The fetcher as a trait object.
    pub fn shared() -> Arc<dyn McpFetch> {
        Arc::new(Self::new())
    }
}

#[async_trait::async_trait]
impl McpFetch for ReqwestFetch {
    async fn fetch(&self, request: McpHttpRequest) -> Result<McpHttpResponse, McpError> {
        let method = match request.method {
            "GET" => reqwest::Method::GET,
            "POST" => reqwest::Method::POST,
            "DELETE" => reqwest::Method::DELETE,
            other => {
                return Err(McpError::transport(format!(
                    "unsupported HTTP method {other}"
                )));
            }
        };
        let mut builder = self.client.request(method, request.url.clone());
        for (name, value) in request.headers.iter() {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = match &request.signal {
            // A send option's signal stops dispatch: if it fired before the request went out, the
            // message must not reach the server.
            Some(signal) if signal.is_aborted() => return Err(McpError::aborted()),
            Some(signal) => {
                let signal = signal.clone();
                tokio::select! {
                    result = builder.send() => result,
                    () = signal.cancelled() => return Err(McpError::aborted()),
                }
            }
            None => builder.send().await,
        };
        let response = response.map_err(|error| McpError::Io(error.to_string()))?;
        let status = response.status().as_u16();
        let mut headers = HeaderMap::new();
        for (name, value) in response.headers() {
            if let Ok(value) = value.to_str() {
                headers.append(name.as_str(), value);
            }
        }
        // The body is forwarded chunk by chunk by a task, so a caller that drops the stream cancels
        // the read and the connection is released rather than buffered.
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        let mut response = response;
        tokio::spawn(async move {
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        if sender.send(Ok(chunk.to_vec())).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(error) => {
                        let _ = sender.send(Err(McpError::Io(error.to_string()))).await;
                        return;
                    }
                }
            }
        });
        let body: BodyStream = receiver;
        Ok(McpHttpResponse {
            status,
            headers,
            body: Some(body),
        })
    }
}
