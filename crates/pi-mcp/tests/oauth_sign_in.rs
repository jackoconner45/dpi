// The sign-in against a real local authorization server.
//
// The flow is exercised over sockets rather than a scripted `McpFetch`: discovery is real HTTP, the
// dynamic registration and token requests are recorded byte for byte, and the loopback callback
// server receives the browser's redirect. What a scripted fetcher cannot show — that the callback
// server answers a browser and that the two halves of a sign-in line up on the same `state` and
// redirect URI — is the reason this test exists.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use pi_mcp::error::{McpError, OAuthError};
use pi_mcp::http::McpFetch;
use pi_mcp::oauth::auth_provider::{
    McpAuthProvider, McpAuthProviderOptions, RefreshOptions, create_mcp_auth_provider,
    refresh_stored_tokens,
};
use pi_mcp::oauth::client_settings::{
    ClientRegistration, McpClientMetadataDocuments, McpOAuthClientOptions, McpOAuthServerStore,
    McpOAuthSettings, RefreshWork, DEFAULT_REDIRECT_URL,
    callback_id, loopback_settings, offers_client_metadata_document, server_specific_path,
    timed_fetch,
};
use pi_mcp::oauth::flow::{OAuthFlowResult, OAuthState};
use pi_mcp::oauth::loopback::{
    LoopbackSignInOptions, LoopbackWaitOptions, listen_for_loopback_sign_in,
    wait_for_loopback_sign_in,
};
use pi_mcp::oauth::provider::McpOAuthStateStore;
use pi_mcp::oauth::sign_in::{
    McpSignInOptions, McpSignInStart, complete_mcp_sign_in, start_mcp_sign_in,
};
use pi_mcp::oauth::types::OAuthChallenge;
use serde_json::{Value, json};

/// One request the mock server received.
#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl Recorded {
    /// `application/x-www-form-urlencoded` fields of the body.
    fn form(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(self.body.as_bytes())
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }
}

/// What the mock server answers.
struct Answer {
    status: u16,
    body: String,
}

/// A minimal HTTP/1.1 server on loopback, answering through a handler.
struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Recorded>>>,
    stopped: Arc<AtomicBool>,
}

impl MockServer {
    fn start(
        handler: impl Fn(&Recorded) -> Answer + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let requests: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let recorded = Arc::clone(&requests);
        let stop = Arc::clone(&stopped);
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                recorded.lock().expect("requests").push(request.clone());
                let answer = handler(&request);
                let response = format!(
                    "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    answer.status,
                    if answer.status == 200 { "OK" } else { "Error" },
                    answer.body.len(),
                    answer.body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            addr,
            requests,
            stopped,
        }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("requests").clone()
    }

    fn clear(&self) {
        self.requests.lock().expect("requests").clear();
    }

    /// The first request whose method and path match.
    fn find(&self, method: &str, path: &str) -> Option<Recorded> {
        self.requests()
            .into_iter()
            .find(|request| request.method == method && request.path == path)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        // Unblock the accept loop with one connection to a server that is going away.
        let _ = TcpStream::connect(self.addr);
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = find_head_end(&buffer) {
            let head = String::from_utf8_lossy(&buffer[..index]).to_string();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            while buffer.len() < index + 4 + length {
                let read = stream.read(&mut chunk).ok()?;
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body = String::from_utf8_lossy(&buffer[index + 4..]).to_string();
            let mut lines = head.lines();
            let mut request_line = lines.next()?.split_whitespace();
            let method = request_line.next()?.to_string();
            let path = request_line.next()?.to_string();
            let headers = lines
                .filter_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
                })
                .collect();
            return Some(Recorded {
                method,
                path,
                headers,
                body,
            });
        }
    }
    None
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

/// The loopback server that receives the browser's redirect, as a browser would reach it. Blocking,
/// so callers run it on a blocking thread: the callback server needs the runtime thread.
async fn hit(url: &str) -> (u16, String) {
    let url = url.to_string();
    tokio::task::spawn_blocking(move || blocking_hit(&url))
        .await
        .expect("join")
}

fn blocking_hit(url: &str) -> (u16, String) {
    let parsed = url::Url::parse(url).expect("url");
    let host = parsed.host_str().expect("host");
    let port = parsed.port().expect("port");
    let mut stream = TcpStream::connect((host, port)).expect("connect callback");
    let target = format!(
        "{}{}",
        parsed.path(),
        parsed
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default()
    );
    stream
        .write_all(
            format!("GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read");
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    (status, body)
}

/// A store that keeps one state in memory and can pretend the refresh lock is busy.
#[derive(Default)]
struct TestStore {
    state: Mutex<Option<OAuthState>>,
    lock_busy: AtomicBool,
    locked: AtomicBool,
}

impl TestStore {
    fn tokens(&self) -> Option<pi_mcp::oauth::types::OAuthTokens> {
        self.state
            .lock()
            .expect("state")
            .as_ref()
            .and_then(|state| state.tokens.clone())
    }
}

#[async_trait::async_trait]
impl McpOAuthStateStore for TestStore {
    async fn load(&self) -> Result<Option<OAuthState>, McpError> {
        Ok(self.state.lock().expect("state").clone())
    }

    async fn save(&self, state: OAuthState) -> Result<(), McpError> {
        *self.state.lock().expect("state") = Some(state);
        Ok(())
    }
}

#[async_trait::async_trait]
impl McpOAuthServerStore for TestStore {
    async fn with_refresh_lock(
        &self,
        work: Box<dyn FnOnce() -> RefreshWork + Send>,
    ) -> Result<(), McpError> {
        if self.lock_busy.load(Ordering::SeqCst) {
            return Err(McpError::OAuth(OAuthError::RefreshLockBusy));
        }
        self.locked.store(true, Ordering::SeqCst);
        let result = work().await;
        self.locked.store(false, Ordering::SeqCst);
        result
    }
}

/// The authorization server: discovery, registration, and a token endpoint that checks PKCE.
struct AuthServer {
    server: MockServer,
    /// The challenge the browser carried, which the token endpoint compares the verifier with.
    expected_challenge: Arc<Mutex<Option<String>>>,
    /// When set, the registration endpoint refuses with this status and body.
    registration_failure: Arc<Mutex<Option<(u16, String)>>>,
}

impl AuthServer {
    fn start() -> Self {
        let expected_challenge: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let refresh_token = Arc::new(Mutex::new("refresh-1".to_string()));
        let token_failure: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let registration_failure: Arc<Mutex<Option<(u16, String)>>> = Arc::new(Mutex::new(None));
        let challenge = Arc::clone(&expected_challenge);
        let refresh = Arc::clone(&refresh_token);
        let failure = Arc::clone(&token_failure);
        let registration_error = Arc::clone(&registration_failure);
        let server = MockServer::start(move |request| {
            let origin = request
                .headers
                .get("host")
                .map(|host| format!("http://{host}"))
                .unwrap_or_default();
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/.well-known/oauth-protected-resource/mcp") => Answer {
                    status: 200,
                    body: json!({
                        "resource": format!("{origin}/mcp"),
                        "authorization_servers": [origin],
                        "scopes_supported": ["read", "write"],
                    })
                    .to_string(),
                },
                ("GET", "/.well-known/oauth-authorization-server") => Answer {
                    status: 200,
                    body: json!({
                        "issuer": origin,
                        "authorization_endpoint": format!("{origin}/authorize"),
                        "token_endpoint": format!("{origin}/token"),
                        "registration_endpoint": format!("{origin}/register"),
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"],
                        "token_endpoint_auth_methods_supported": ["none"],
                        "scopes_supported": ["read", "write"],
                        "client_id_metadata_document_supported": false,
                    })
                    .to_string(),
                },
                ("POST", "/register") => {
                    if let Some((status, body)) = registration_error.lock().expect("registration").clone()
                    {
                        return Answer { status, body };
                    }
                    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
                    let redirect_uris = body
                        .get("redirect_uris")
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    Answer {
                        status: 200,
                        body: json!({
                            "client_id": "client-1",
                            "client_secret": "secret-1",
                            "redirect_uris": redirect_uris,
                            "token_endpoint_auth_method": "none",
                            "grant_types": ["authorization_code", "refresh_token"],
                        })
                        .to_string(),
                    }
                }
                ("POST", "/token") => {
                    if let Some(error) = failure.lock().expect("failure").clone() {
                        return Answer {
                            status: 400,
                            body: error.to_string(),
                        };
                    }
                    let form = request.form();
                    match form.get("grant_type").map(String::as_str) {
                        Some("authorization_code") => {
                            let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                            let expected = challenge.lock().expect("challenge").clone();
                            if expected.as_deref() != Some(challenge_of(&verifier).as_str()) {
                                return Answer {
                                    status: 400,
                                    body: json!({
                                        "error": "invalid_grant",
                                        "error_description": "PKCE verification failed",
                                    })
                                    .to_string(),
                                };
                            }
                            Answer {
                                status: 200,
                                body: json!({
                                    "access_token": "access-1",
                                    "token_type": "bearer",
                                    "expires_in": 3600,
                                    "refresh_token": refresh.lock().expect("refresh").clone(),
                                    "scope": "read write",
                                })
                                .to_string(),
                            }
                        }
                        Some("refresh_token") => {
                            if form.get("refresh_token").map(String::as_str)
                                != Some(refresh.lock().expect("refresh").as_str())
                            {
                                return Answer {
                                    status: 400,
                                    body: json!({
                                        "error": "invalid_grant",
                                        "error_description": "unknown refresh token",
                                    })
                                    .to_string(),
                                };
                            }
                            let next = "access-2".to_string();
                            *refresh.lock().expect("refresh") = "refresh-2".to_string();
                            Answer {
                                status: 200,
                                body: json!({
                                    "access_token": next,
                                    "token_type": "bearer",
                                    "expires_in": 3600,
                                })
                                .to_string(),
                            }
                        }
                        _ => Answer {
                            status: 400,
                            body: json!({"error": "unsupported_grant_type"}).to_string(),
                        },
                    }
                }
                _ => Answer {
                    status: 404,
                    body: json!({"error": "not_found"}).to_string(),
                },
            }
        });
        Self {
            server,
            expected_challenge,
            registration_failure,
        }
    }

    fn origin(&self) -> String {
        self.server.origin()
    }

    fn server_url(&self) -> String {
        format!("{}/mcp", self.origin())
    }
}

/// `base64url(sha256(verifier))`, which the token endpoint checks.
fn challenge_of(verifier: &str) -> String {
    pi_mcp::oauth::flow::pkce_challenge(verifier)
}

fn settings() -> McpOAuthSettings {
    McpOAuthSettings {
        client_name: Some("pi".into()),
        ..McpOAuthSettings::default()
    }
}

fn fetch() -> Arc<dyn McpFetch> {
    Arc::new(pi_mcp::fetch_reqwest::ReqwestFetch::new())
}

/// The end-to-end sign-in: discovery, dynamic registration, PKCE, the browser redirect, and the
/// code exchange.
#[tokio::test]
async fn an_authorization_code_sign_in_runs_the_whole_flow() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    let loopback = listen_for_loopback_sign_in(LoopbackSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_metadata_documents: None,
        render_page: None,
    })
    .await
    .expect("loopback");
    let sign_in = McpSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_name: "pi".into(),
        client_metadata_documents: None,
        redirect_url: loopback.redirect_url.clone(),
        challenge: Some(OAuthChallenge {
            resource_metadata_url: None,
            scope: Some("read".into()),
            error: None,
            error_description: None,
        }),
        signal: None,
        fetch: fetch(),
    };
    let start = start_mcp_sign_in(&sign_in).await.expect("start");
    let McpSignInStart::Redirect(authorization) = start else {
        panic!("a browser step");
    };

    // Discovery: the resource metadata at the server's path, then the authorization server's.
    let paths: Vec<String> = server
        .server
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        paths,
        vec![
            "/.well-known/oauth-protected-resource/mcp".to_string(),
            "/.well-known/oauth-authorization-server".to_string(),
            "/register".to_string(),
        ]
    );

    // Dynamic registration: a native loopback client named pi, with the callback as its redirect.
    let registration: Value = serde_json::from_str(
        &server
            .server
            .find("POST", "/register")
            .expect("registration")
            .body,
    )
    .expect("json");
    assert_eq!(registration["client_name"], json!("pi"));
    assert_eq!(registration["application_type"], json!("native"));
    assert_eq!(registration["token_endpoint_auth_method"], json!("none"));
    assert_eq!(registration["scope"], json!("read"));
    assert_eq!(
        registration["redirect_uris"],
        json!([loopback.redirect_url.clone()])
    );

    // The authorization request carries PKCE, the state, the resource and the merged scope.
    let authorization_url = url::Url::parse(&authorization.authorization_url).expect("url");
    let query: HashMap<String, String> = authorization_url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
    assert_eq!(query.get("client_id").map(String::as_str), Some("client-1"));
    assert_eq!(
        query.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        query.get("redirect_uri").map(String::as_str),
        Some(loopback.redirect_url.as_str())
    );
    assert_eq!(
        query.get("resource").map(String::as_str),
        Some(server.server_url().as_str())
    );
    assert_eq!(query.get("scope").map(String::as_str), Some("read"));
    assert_eq!(
        authorization.state,
        query.get("state").cloned().expect("state")
    );
    *server.expected_challenge.lock().expect("challenge") =
        query.get("code_challenge").cloned();

    // The browser follows the authorization server's redirect to the loopback callback. The wait
    // is registered first, as the application shows the URL before the user opens it.
    let callback_url = format!(
        "{}?code=code-1&state={}&iss={}",
        authorization.redirect_url,
        authorization.state,
        url::form_urlencoded::byte_serialize(server.origin().as_bytes()).collect::<String>()
    );
    let wait = wait_for_loopback_sign_in(LoopbackWaitOptions {
        callback: &loopback.callback,
        authorization: &authorization,
        prompt_for_redirect_url: None,
        signal: None,
    });
    let (response, (status, body)) = tokio::join!(wait, hit(&callback_url));
    assert_eq!(status, 200);
    assert_eq!(body, "Authorization complete. You may close this window.");
    let response = response.expect("callback");
    assert_eq!(response.code, "code-1");
    assert_eq!(response.iss.as_deref(), Some(server.origin().as_str()));

    complete_mcp_sign_in(&sign_in, &authorization, &response)
        .await
        .expect("complete");

    // The token request carried the verifier and the same redirect URI, and the tokens were saved.
    let token_request = server.server.find("POST", "/token").expect("token");
    let form = token_request.form();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(form.get("code").map(String::as_str), Some("code-1"));
    assert_eq!(
        form.get("redirect_uri").map(String::as_str),
        Some(loopback.redirect_url.as_str())
    );
    assert_eq!(
        form.get("resource").map(String::as_str),
        Some(server.server_url().as_str())
    );
    assert!(form.contains_key("code_verifier"));
    let stored = store.tokens().expect("tokens");
    assert_eq!(stored.access_token, "access-1");
    assert_eq!(stored.refresh_token.as_deref(), Some("refresh-1"));
    assert_eq!(stored.scope.as_deref(), Some("read write"));
    // The state survives the sign-in, so `complete` can find it on a second call.
    assert_eq!(
        store
            .state
            .lock()
            .expect("state")
            .as_ref()
            .and_then(|state| state.oauth_state.clone())
            .as_deref(),
        Some(authorization.state.as_str())
    );
    loopback.callback.close();
}

/// A second call with the same authorization response after another sign-in started must fail, and a
/// response with the wrong state must fail before any request.
#[tokio::test]
async fn a_response_from_another_sign_in_is_refused() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    let options = McpSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_name: "pi".into(),
        client_metadata_documents: None,
        redirect_url: DEFAULT_REDIRECT_URL.into(),
        challenge: None,
        signal: None,
        fetch: fetch(),
    };
    let authorization = pi_mcp::oauth::sign_in::McpSignInRedirect {
        authorization_url: "https://auth.example/authorize".into(),
        redirect_url: DEFAULT_REDIRECT_URL.into(),
        state: "state-1".into(),
        scope: None,
    };
    let stale = pi_mcp::oauth::callback::OAuthCallback {
        code: "c".into(),
        state: "state-2".into(),
        iss: None,
    };
    let error = complete_mcp_sign_in(&options, &authorization, &stale)
        .await
        .expect_err("another sign-in");
    assert_eq!(
        error.to_string(),
        "The authorization response belongs to a different sign-in"
    );

    // The state matches, but the store has no pending sign-in with it.
    let matching = pi_mcp::oauth::callback::OAuthCallback {
        code: "c".into(),
        state: "state-1".into(),
        iss: None,
    };
    let error = complete_mcp_sign_in(&options, &authorization, &matching)
        .await
        .expect_err("no pending sign-in");
    assert_eq!(
        error.to_string(),
        "Another sign-in to this MCP server started since; sign in again"
    );
    assert!(server.server.requests().is_empty());
}

/// A refresh signs in without a browser.
#[tokio::test]
async fn a_stored_refresh_token_signs_in_without_a_browser() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    store
        .save(OAuthState {
            server_url: server.server_url(),
            client_information: Some(pi_mcp::oauth::types::OAuthClientInformationFull {
                client_id: "client-1".into(),
                client_secret: Some("secret-1".into()),
                redirect_uris: vec![DEFAULT_REDIRECT_URL.into()],
                ..Default::default()
            }),
            tokens: Some(pi_mcp::oauth::types::OAuthTokens {
                access_token: "expired".into(),
                token_type: "bearer".into(),
                expires_in: None,
                scope: Some("read write".into()),
                refresh_token: Some("refresh-1".into()),
                id_token: None,
                extra: Default::default(),
            }),
            ..Default::default()
        })
        .await
        .expect("save");
    let options = McpSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_name: "pi".into(),
        client_metadata_documents: None,
        redirect_url: DEFAULT_REDIRECT_URL.into(),
        challenge: None,
        signal: None,
        fetch: fetch(),
    };
    let start = start_mcp_sign_in(&options).await.expect("start");
    assert_eq!(start, McpSignInStart::Authorized);
    let stored = store.tokens().expect("tokens");
    assert_eq!(stored.access_token, "access-2");
    // The response named no refresh token, so the one that was used is kept (RFC 6749 §6).
    assert_eq!(stored.refresh_token.as_deref(), Some("refresh-1"));
    // A refresh keeps the granted scope.
    assert_eq!(stored.scope.as_deref(), Some("read write"));
    let form = server.server.find("POST", "/token").expect("token").form();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        form.get("client_id").map(String::as_str),
        Some("client-1")
    );
}

/// A busy refresh lock sends the sign-in to the browser instead of failing it.
#[tokio::test]
async fn a_busy_refresh_lock_goes_to_the_browser() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    store.lock_busy.store(true, Ordering::SeqCst);
    store
        .save(OAuthState {
            server_url: server.server_url(),
            tokens: Some(pi_mcp::oauth::types::OAuthTokens {
                access_token: "expired".into(),
                token_type: "bearer".into(),
                expires_in: None,
                scope: None,
                refresh_token: Some("refresh-1".into()),
                id_token: None,
                extra: Default::default(),
            }),
            ..Default::default()
        })
        .await
        .expect("save");
    let options = McpSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_name: "pi".into(),
        client_metadata_documents: None,
        redirect_url: DEFAULT_REDIRECT_URL.into(),
        challenge: None,
        signal: None,
        fetch: fetch(),
    };
    let start = start_mcp_sign_in(&options).await.expect("start");
    assert!(matches!(start, McpSignInStart::Redirect(_)));
    // The refresh never reached the token endpoint.
    assert!(server.server.find("POST", "/token").is_none());
}

/// The auth provider refreshes an expired token before sending it, and reports the server's
/// challenge to the sign-in.
#[tokio::test]
async fn an_expired_token_is_refreshed_by_the_provider() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    store
        .save(OAuthState {
            server_url: server.server_url(),
            client_information: Some(pi_mcp::oauth::types::OAuthClientInformationFull {
                client_id: "client-1".into(),
                redirect_uris: vec![DEFAULT_REDIRECT_URL.into()],
                ..Default::default()
            }),
            tokens: Some(pi_mcp::oauth::types::OAuthTokens {
                access_token: "access-1".into(),
                token_type: "bearer".into(),
                expires_in: Some(60.0),
                scope: None,
                refresh_token: Some("refresh-1".into()),
                id_token: None,
                extra: Default::default(),
            }),
            // Already inside the 30-second skew, so the provider refreshes before sending.
            tokens_expire_at: Some(0.0),
            ..Default::default()
        })
        .await
        .expect("save");
    let provider: Arc<dyn McpAuthProvider> = create_mcp_auth_provider(McpAuthProviderOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: Arc::new(|| Ok(settings())),
        client_name: "pi".into(),
        client_metadata_documents: None,
        on_challenge: Arc::new(|_| {}),
        redirect_url: None,
        fetch: fetch(),
    });
    let token = pi_mcp::AuthProvider::token(provider.as_ref())
        .await
        .expect("token");
    assert_eq!(token.as_deref(), Some("access-2"));
    provider.settled().await;
    assert!(server.server.find("POST", "/token").is_some());
}

/// A registration the server refuses reports its status and body, which is the original's
/// `OAuthRegistrationError` message.
#[tokio::test]
async fn a_refused_registration_reports_the_status_and_body() {
    let server = AuthServer::start();
    *server.registration_failure.lock().expect("registration") =
        Some((403, "registration disabled".to_string()));
    let store = Arc::new(TestStore::default());
    let options = McpSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_name: "pi".into(),
        client_metadata_documents: None,
        redirect_url: DEFAULT_REDIRECT_URL.into(),
        challenge: None,
        signal: None,
        fetch: fetch(),
    };
    let error = start_mcp_sign_in(&options).await.expect_err("refused");
    assert!(matches!(
        error,
        McpError::OAuth(OAuthError::Registration { status: 403, .. })
    ));
    assert_eq!(
        error.to_string(),
        "OAuth dynamic client registration failed with status 403: registration disabled"
    );
    assert!(server.server.find("POST", "/token").is_none());
}

/// The messages a browser page and a cancelled sign-in report.
#[tokio::test]
async fn the_callback_page_reports_the_authorization_error() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    let loopback = listen_for_loopback_sign_in(LoopbackSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_metadata_documents: None,
        render_page: None,
    })
    .await
    .expect("loopback");
    let authorization = pi_mcp::oauth::sign_in::McpSignInRedirect {
        authorization_url: "https://auth.example/authorize".into(),
        redirect_url: loopback.redirect_url.clone(),
        state: "state-1".into(),
        scope: None,
    };
    let error_url = format!(
        "{}?error=access_denied&error_description=The%20user%20refused&state=state-1",
        loopback.redirect_url
    );
    let respond = hit(&error_url);
    let wait = wait_for_loopback_sign_in(LoopbackWaitOptions {
        callback: &loopback.callback,
        authorization: &authorization,
        prompt_for_redirect_url: None,
        signal: None,
    });
    let (result, (status, body)) = tokio::join!(wait, respond);
    assert_eq!(status, 200);
    assert!(body.starts_with("Authorization failed. You may close this window."));
    assert!(body.ends_with("The user refused"));
    assert_eq!(result.expect_err("error").to_string(), "The user refused");

    // A state nobody is waiting for is refused with the page the original renders.
    let (status, body) = hit(&format!(
        "{}?code=c&state=unknown",
        loopback.redirect_url
    ))
    .await;
    assert_eq!(status, 400);
    assert_eq!(body, "Invalid or expired OAuth state");
    // A path the server does not serve is a 404.
    let (status, body) = hit(&format!(
        "{}?code=c&state=unknown",
        loopback.redirect_url.replace("/callback", "/elsewhere")
    ))
    .await;
    assert_eq!(status, 404);
    assert_eq!(body, "Not found");
    loopback.callback.close();
}

/// A cancelled sign-in reports the cancellation, not a timeout.
#[tokio::test]
async fn an_aborted_sign_in_is_cancelled() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    let controller = pi_mcp::AbortController::new();
    let options = McpSignInOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_name: "pi".into(),
        client_metadata_documents: None,
        redirect_url: DEFAULT_REDIRECT_URL.into(),
        challenge: None,
        signal: Some(controller.signal()),
        fetch: fetch(),
    };
    controller.abort("user");
    let error = start_mcp_sign_in(&options).await.expect_err("cancelled");
    assert!(matches!(
        error,
        McpError::OAuth(OAuthError::Cancelled)
    ));
    assert_eq!(error.to_string(), "Sign-in cancelled");
}

/// The loopback settings and the client documents agree on the server-specific path.
#[tokio::test]
async fn a_client_document_lists_the_server_specific_redirect_uri() {
    let server = AuthServer::start();
    let documents = McpClientMetadataDocuments::new("https://pi.dev/oauth", |url| {
        url.starts_with("http://127.0.0.1")
    });
    let settings = McpOAuthSettings {
        client_registration: ClientRegistration::Auto,
        client_name: None,
        ..settings()
    };
    let loopback = loopback_settings(&settings).expect("loopback");
    assert!(offers_client_metadata_document(
        &settings,
        Some(&documents),
        &loopback.url
    ));
    assert_eq!(
        server_specific_path(&loopback.path, &server.server_url()),
        format!(
            "/callback/{}",
            callback_id(&server.server_url()).expect("id")
        )
    );
    let _ = timed_fetch(fetch());
}

/// `refresh_stored_tokens` reports `Redirect` when no client can refresh, which is what sends the
/// user to the browser.
#[tokio::test]
async fn a_refresh_without_a_stored_client_reports_redirect() {
    let server = AuthServer::start();
    let store = Arc::new(TestStore::default());
    let client = McpOAuthClientOptions {
        server_url: server.server_url(),
        store: Arc::clone(&store) as Arc<dyn McpOAuthServerStore>,
        settings: settings(),
        client_name: "pi".into(),
        client_metadata_documents: None,
    };
    let state = OAuthState {
        server_url: server.server_url(),
        tokens: Some(pi_mcp::oauth::types::OAuthTokens {
            access_token: "a".into(),
            token_type: "bearer".into(),
            expires_in: None,
            scope: None,
            refresh_token: Some("refresh-1".into()),
            id_token: None,
            extra: Default::default(),
        }),
        ..Default::default()
    };
    let result = refresh_stored_tokens(
        &client,
        &state,
        &RefreshOptions {
            fetch: fetch(),
            challenge: None,
            redirect_url: None,
        },
    )
    .await
    .expect("result");
    assert_eq!(result, OAuthFlowResult::Redirect);
}
