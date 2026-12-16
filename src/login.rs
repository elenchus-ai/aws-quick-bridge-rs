//! Amazon Quick 浏览器登录本地 OAuth 回调服务。

use crate::config::{AccountRecord, Settings};
use crate::oauth::{LoginFlow, OAuthError};
use anyhow::{Result, anyhow};
use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::serve::Listener;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, oneshot, watch};

const MAX_CALLBACK_BYTES: usize = 16 * 1024;

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_page(ok: bool, title: &str, detail: &str) -> Html<String> {
    let color = if ok { "#1a1a1a" } else { "#8a1c1c" };
    Html(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{t}</title>\
        <style>body{{font-family:system-ui,sans-serif;max-width:36rem;margin:4rem auto;padding:0 1rem;color:{color}}}</style>\
        </head><body><h2>{t}</h2><p>{d}</p></body></html>",
        t = escape_html(title),
        d = escape_html(detail),
    ))
}

struct LoginState {
    flow: Mutex<LoginFlow>,
    cfg: Settings,
    port: u16,
    login_url: String,
    done: Mutex<Option<oneshot::Sender<Result<AccountRecord>>>>,
    closed: watch::Receiver<bool>,
}

#[derive(Clone, Copy)]
enum CallbackStage {
    Discovery,
    Authorization,
}

enum CallbackOutcome {
    Authorize(String),
    Completed(String),
}

pub enum ManualCallback {
    Authorize(String),
    Completed,
}

#[derive(Clone)]
pub struct BrowserSignInSubmitter(Arc<LoginState>);

impl BrowserSignInSubmitter {
    /// Submit a copied loopback address without requesting the URL.
    pub async fn submit_callback(&self, input: &str) -> Result<ManualCallback> {
        let (stage, params) = parse_pasted_callback(input, self.0.port)?;
        Ok(match self.0.submit(stage, &params).await? {
            CallbackOutcome::Authorize(url) => ManualCallback::Authorize(url),
            CallbackOutcome::Completed(_) => ManualCallback::Completed,
        })
    }
}

fn sign_in_over() -> OAuthError {
    OAuthError::Step(410, "Sign-in is over. Start the sign-in again.".into())
}

fn callback_params(query: &str) -> Result<HashMap<String, String>, OAuthError> {
    if query.len() > MAX_CALLBACK_BYTES {
        return Err(OAuthError::Step(400, "The callback is too long.".into()));
    }
    let mut params = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if params
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return Err(OAuthError::Step(
                400,
                "The callback contains duplicate parameters.".into(),
            ));
        }
    }
    Ok(params)
}

fn parse_pasted_callback(
    input: &str,
    port: u16,
) -> Result<(CallbackStage, HashMap<String, String>)> {
    let invalid_url = || anyhow!("Paste the complete loopback callback address for this sign-in.");
    let input = input.trim();
    if input.len() > MAX_CALLBACK_BYTES || input.contains('#') {
        return Err(invalid_url());
    }
    let (destination, query) = input
        .strip_prefix("http://")
        .and_then(|address| address.split_once('?'))
        .ok_or_else(invalid_url)?;
    let (authority, path) = destination.split_once('/').unwrap_or((destination, ""));
    let host = authority
        .strip_suffix(&format!(":{port}"))
        .or_else(|| (port == 80).then_some(authority));
    if !matches!(host, Some("127.0.0.1" | "localhost" | "[::1]")) {
        return Err(invalid_url());
    }
    let stage = match path {
        "callback" => CallbackStage::Discovery,
        "" | "index.html" => CallbackStage::Authorization,
        _ => return Err(invalid_url()),
    };
    Ok((stage, callback_params(query)?))
}

impl LoginState {
    async fn finish(&self, result: Result<AccountRecord>) -> bool {
        self.done
            .lock()
            .await
            .take()
            .is_some_and(|sender| sender.send(result).is_ok())
    }

    async fn submit(
        &self,
        stage: CallbackStage,
        params: &HashMap<String, String>,
    ) -> Result<CallbackOutcome, OAuthError> {
        let mut closed = self.closed.clone();
        tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => Err(sign_in_over()),
            result = self.submit_active(stage, params) => result,
        }
    }

    async fn submit_active(
        &self,
        stage: CallbackStage,
        params: &HashMap<String, String>,
    ) -> Result<CallbackOutcome, OAuthError> {
        // The same lock serializes discovery and completion for both input paths.
        let mut flow = self.flow.lock().await;
        if self.done.lock().await.is_none() {
            return Err(sign_in_over());
        }
        match stage {
            CallbackStage::Discovery => {
                flow.validate_discovery_callback(params, &self.cfg)?;
                match flow.process_discovery(params, &self.cfg).await {
                    Ok(url) => Ok(CallbackOutcome::Authorize(url)),
                    Err(error) => self.fail(error).await,
                }
            }
            CallbackStage::Authorization => {
                flow.validate_authorization_callback(params)?;
                let mut record = match flow.complete(params, &self.cfg).await {
                    Ok(record) => record,
                    Err(error) => return self.fail(error).await,
                };
                if record.refresh.is_empty() {
                    record.refresh = "none".to_string();
                }
                let account = record.display_label();
                if self.finish(Ok(record)).await {
                    Ok(CallbackOutcome::Completed(account))
                } else {
                    Err(sign_in_over())
                }
            }
        }
    }

    async fn fail(&self, error: OAuthError) -> Result<CallbackOutcome, OAuthError> {
        self.finish(Err(anyhow!(error.to_string()))).await;
        Err(error)
    }
}

fn redirect_to(url: &str) -> Response {
    (
        StatusCode::FOUND,
        [(header::CACHE_CONTROL, "no-store"), (header::LOCATION, url)],
    )
        .into_response()
}

async fn handle_start(State(st): State<Arc<LoginState>>) -> Response {
    redirect_to(&st.login_url)
}

async fn handle_callback(State(st): State<Arc<LoginState>>, RawQuery(query): RawQuery) -> Response {
    callback_response(&st, CallbackStage::Discovery, query.as_deref()).await
}

async fn handle_root(State(st): State<Arc<LoginState>>, RawQuery(query): RawQuery) -> Response {
    callback_response(&st, CallbackStage::Authorization, query.as_deref()).await
}

async fn callback_response(st: &LoginState, stage: CallbackStage, query: Option<&str>) -> Response {
    let result = match query.map(callback_params) {
        Some(Ok(params)) => st.submit(stage, &params).await,
        Some(Err(error)) => Err(error),
        None => Err(OAuthError::Step(
            404,
            "This address is not part of the sign-in.".into(),
        )),
    };
    let (status, ok, title, message) = match result {
        Ok(CallbackOutcome::Authorize(url)) => return redirect_to(&url),
        Ok(CallbackOutcome::Completed(account)) => (
            StatusCode::OK,
            true,
            "Login complete",
            format!("{account} is signed in. You can close this tab."),
        ),
        Err(error) => (
            StatusCode::from_u16(error.step_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            false,
            "Sign-in failed",
            error.to_string(),
        ),
    };
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render_page(ok, title, &message),
    )
        .into_response()
}

pub struct BrowserSignInHandle {
    pub start_url: String,
    pub login_url: String,
    pub port: u16,
    rx: oneshot::Receiver<Result<AccountRecord>>,
    shutdown: Option<oneshot::Sender<()>>,
    submitter: BrowserSignInSubmitter,
}

impl BrowserSignInHandle {
    pub async fn wait(self) -> Result<AccountRecord> {
        self.rx
            .await
            .map_err(|_| anyhow!("sign-in was cancelled"))?
    }

    pub fn submitter(&self) -> BrowserSignInSubmitter {
        self.submitter.clone()
    }

    pub fn cancel(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }

    /// 取出用于外部主动取消登录的关闭信号发送端。
    pub fn take_shutdown(&mut self) -> Option<oneshot::Sender<()>> {
        self.shutdown.take()
    }
}

struct LoopbackListener {
    ipv4: TcpListener,
    ipv6: Option<TcpListener>,
}

impl LoopbackListener {
    async fn bind(port: u16, use_ipv6: bool) -> io::Result<Self> {
        let ipv4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let ipv6 = if use_ipv6 {
            let port = ipv4.local_addr()?.port();
            Some(TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await?)
        } else {
            None
        };
        Ok(Self { ipv4, ipv6 })
    }
}

impl Listener for LoopbackListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        if let Some(ipv6) = &mut self.ipv6 {
            tokio::select! {
                accepted = Listener::accept(&mut self.ipv4) => accepted,
                accepted = Listener::accept(ipv6) => accepted,
            }
        } else {
            Listener::accept(&mut self.ipv4).await
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.ipv4.local_addr()
    }
}

async fn bind_loopback(preferred_port: u16) -> io::Result<LoopbackListener> {
    // Discovery returns to localhost, which can resolve to either loopback address.
    let use_ipv6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.is_ok();
    let preferred_ports =
        (preferred_port..=preferred_port.saturating_add(3)).filter(|_| preferred_port != 0);
    // An ephemeral port allocated on IPv4 can already be occupied on IPv6.
    for port in preferred_ports.chain([0, 0]) {
        if let Ok(listener) = LoopbackListener::bind(port, use_ipv6).await {
            return Ok(listener);
        }
    }
    LoopbackListener::bind(0, use_ipv6).await
}

pub async fn start_browser_sign_in(cfg: &Settings) -> Result<BrowserSignInHandle> {
    let listener = bind_loopback(cfg.callback_port)
        .await
        .map_err(|error| anyhow!("Cannot start the local sign-in callback: {error}"))?;
    let port = listener.local_addr()?.port();
    let flow = LoginFlow::new(&cfg.stage, port, &cfg.app_version);
    let login_url = flow.login_url(cfg);

    let (done_tx, done_rx) = oneshot::channel();
    let (shut_tx, shut_rx) = oneshot::channel::<()>();
    let (closed_tx, closed) = watch::channel(false);

    let state = Arc::new(LoginState {
        flow: Mutex::new(flow),
        cfg: cfg.clone(),
        port,
        login_url: login_url.clone(),
        done: Mutex::new(Some(done_tx)),
        closed,
    });
    let submitter = BrowserSignInSubmitter(state.clone());

    let app = Router::new()
        .route("/start", get(handle_start))
        .route("/callback", get(handle_callback))
        .route("/", get(handle_root))
        .route("/index.html", get(handle_root))
        .with_state(state.clone());

    let timeout = tokio::time::Duration::from_millis(cfg.login_timeout_ms.max(5_000));
    tokio::spawn(async move {
        let stop_state = state.clone();
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let reason = tokio::select! {
                    _ = shut_rx => "sign-in was cancelled",
                    _ = tokio::time::sleep(timeout) => "the sign-in timed out",
                };
                stop_state.finish(Err(anyhow!(reason))).await;
                closed_tx.send_replace(true);
            })
            .await;
        if served.is_err() {
            state
                .finish(Err(anyhow!(
                    "The local sign-in listener stopped unexpectedly."
                )))
                .await;
        }
    });

    let cb = format!("http://localhost:{port}/callback");
    let start_url = format!(
        "http://127.0.0.1:{port}/start?redirect_uri={}",
        urlencoding::encode(&cb)
    );
    Ok(BrowserSignInHandle {
        start_url,
        login_url,
        port,
        rx: done_rx,
        shutdown: Some(shut_tx),
        submitter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, http::HeaderMap, routing::post};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    #[test]
    fn rejects_pasted_addresses_outside_the_active_callback() {
        let port = 18081;
        for input in [
            "authorization-code",
            "https://127.0.0.1:18081/?code=a",
            "http://localhost:18080/?code=a",
            "http://127.0.0.1:18081/another?code=a",
            "http://127.0.0.1:18081/another/../callback?nonce=a",
            "http://localhost:18081@other.example/?code=a",
            "http://2130706433:18081/?code=a",
            "http://[::2]:18081/?code=a",
            "http://[::1]:18080/?code=a",
            "http://localhost:18081/?code=a#fragment",
            "http://localhost:18081/?code=a&%63ode=b",
            "http://localhost:18081/?code=a&state=s&state=t",
        ] {
            assert!(parse_pasted_callback(input, port).is_err());
        }
        assert!(matches!(
            parse_pasted_callback(" http://localhost:18081/callback?nonce=a ", port),
            Ok((CallbackStage::Discovery, _))
        ));
        assert!(matches!(
            parse_pasted_callback("http://127.0.0.1:18081/?code=a&state=s", port),
            Ok((CallbackStage::Authorization, _))
        ));
        assert!(matches!(
            parse_pasted_callback("http://[::1]:18081/callback?nonce=a", port),
            Ok((CallbackStage::Discovery, _))
        ));
    }

    #[tokio::test]
    async fn browser_discovery_callback_is_reachable_over_both_loopback_addresses() {
        let Ok(occupied) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await else {
            return;
        };
        let occupied_port = occupied.local_addr().unwrap().port();
        let browser = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap();
        for callback_port in [0, occupied_port] {
            let cfg = Settings::from_options(
                json!({"callback_port": callback_port}).as_object().unwrap(),
            );
            let handle = start_browser_sign_in(&cfg).await.unwrap();
            assert_ne!(handle.port, occupied_port);
            for host in ["127.0.0.1", "[::1]"] {
                let url = format!("http://{host}:{}/callback?nonce=invalid", handle.port);
                let response = browser
                    .get(url)
                    .send()
                    .await
                    .expect("reach the callback service");
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert!(
                    response
                        .text()
                        .await
                        .unwrap()
                        .contains("Discovery nonce mismatch")
                );
            }
            handle.cancel();
        }
    }

    #[tokio::test]
    async fn pasted_discovery_and_racing_final_callbacks_share_one_exchange() {
        let existing = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let preferred_port = existing.local_addr().unwrap().port();
        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", upstream.local_addr().unwrap());
        let exchanges = Arc::new(Mutex::new(Vec::<Value>::new()));
        let mock =
            Router::new()
                .route(
                    "/client/register",
                    post(|| async {
                        Json(json!({"clientId": "test-client", "clientSecret": "test-secret"}))
                    }),
                )
                .route(
                    "/token",
                    post(
                        |State(exchanges): State<Arc<Mutex<Vec<Value>>>>,
                         Json(body): Json<Value>| async move {
                            exchanges.lock().await.push(body);
                            Json(json!({
                                "accessToken": "test-access",
                                "refreshToken": "test-refresh",
                                "expiresIn": 3600,
                            }))
                        },
                    ),
                )
                .route(
                    "/integration/quick-work/user-info",
                    post(|headers: HeaderMap| async move {
                        assert_eq!(headers[header::AUTHORIZATION], "Bearer test-access");
                        Json(json!({"email": "test@example.com"}))
                    }),
                )
                .with_state(exchanges.clone());
        let upstream = tokio::spawn(async move { axum::serve(upstream, mock).await.unwrap() });
        let cfg = Settings::from_options(
            json!({
                "callback_port": preferred_port,
                "discovery_url": format!("{base}/sn"),
                "oidc_base": base,
                "data_plane_url": base,
                "proxy": "direct",
            })
            .as_object()
            .unwrap(),
        );
        let handle = start_browser_sign_in(&cfg).await.unwrap();
        let submitter = handle.submitter();
        let port = handle.port;
        assert_ne!(preferred_port, port);
        let discovery = url::Url::parse(&handle.login_url).unwrap();
        let surface = discovery
            .query_pairs()
            .find(|(key, _)| key == "qwSurface")
            .unwrap()
            .1;
        let parts: Vec<_> = surface.split(':').collect();
        assert_eq!(parts[2].parse::<u16>().unwrap(), port);
        let nonce = parts[1];

        let forged_error = format!(
            "http://localhost:{port}/callback?nonce=wrong&error=denied&error_description=test-secret"
        );
        let error = submitter
            .submit_callback(&forged_error)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("nonce mismatch"));
        assert!(!error.to_string().contains("test-secret"));
        let discovery_callback = format!(
            "http://localhost:{port}/callback?nonce={nonce}&issuerUrl=https%3A%2F%2Fissuer.example"
        );
        let ManualCallback::Authorize(authorize) = submitter
            .submit_callback(&discovery_callback)
            .await
            .unwrap()
        else {
            panic!("the discovery callback should provide an authorization page");
        };
        let authorize = url::Url::parse(&authorize).unwrap();
        let query: HashMap<_, _> = authorize.query_pairs().into_owned().collect();
        let redirect = format!("http://127.0.0.1:{port}");
        assert_eq!(query["redirect_uri"], redirect);
        assert_eq!(query["code_challenge_method"], "S256");

        let forged_error =
            format!("{redirect}/?state=wrong&error=denied&error_description=test-secret");
        let error = submitter
            .submit_callback(&forged_error)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("state mismatch"));
        assert!(!error.to_string().contains("test-secret"));
        let final_callback = format!("{redirect}/?code=test-code&state={}", query["state"]);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (browser, manual) = tokio::join!(
            client.get(&final_callback).send(),
            submitter.submit_callback(&final_callback),
        );
        let status = browser.unwrap().status();
        assert!(
            status == StatusCode::OK && manual.is_err()
                || status == StatusCode::GONE && matches!(manual, Ok(ManualCallback::Completed))
        );
        let account = handle.wait().await.unwrap();
        assert_eq!(account.account_id, "test@example.com");
        assert_eq!(account.refresh, "test-refresh");
        let exchanged = exchanges.lock().await;
        assert_eq!(exchanged.len(), 1);
        assert_eq!(exchanged[0]["code"], "test-code");
        assert_eq!(exchanged[0]["redirectUri"], redirect);
        let verifier = exchanged[0]["codeVerifier"].as_str().unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)),
            query["code_challenge"]
        );
        upstream.abort();
    }

    #[tokio::test]
    async fn cancelled_attempt_rejects_a_late_pasted_callback() {
        let cfg = Settings::from_options(json!({"callback_port": 0}).as_object().unwrap());
        let mut handle = start_browser_sign_in(&cfg).await.unwrap();
        let callback = format!("http://localhost:{}/?code=a&state=s", handle.port);
        let submitter = handle.submitter();
        handle.take_shutdown().unwrap().send(()).unwrap();
        assert!(
            handle
                .wait()
                .await
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        let late = submitter.submit_callback(&callback).await.err().unwrap();
        assert!(late.to_string().contains("Sign-in is over"));
    }
}
