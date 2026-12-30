use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use chrono::Utc;
use futures_util::stream;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::assets::{AssetError, AssetSource, AssetStore};
use crate::cost::CostBridge;
use crate::paths::Env;
use crate::poller::{PollerEvent, QuotaPoller};
use crate::types::Backend;
use crate::update::{self, UpdateConfig, UpdateHandle};

pub const HEARTBEAT_DURATION: Duration = Duration::from_secs(15);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(1_500);
const CSP_VALUE: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Clone)]
pub struct BackendRuntime {
    pub poller: Arc<QuotaPoller>,
    pub cost: Arc<CostBridge>,
}

#[derive(Clone)]
pub struct ServerBackends {
    pub default: Backend,
    pub runtimes: HashMap<Backend, BackendRuntime>,
}

impl ServerBackends {
    pub fn single(backend: Backend, poller: Arc<QuotaPoller>, cost: Arc<CostBridge>) -> Self {
        let mut runtimes = HashMap::new();
        runtimes.insert(backend, BackendRuntime { poller, cost });
        Self {
            default: backend,
            runtimes,
        }
    }

    pub fn new(default: Backend, runtimes: HashMap<Backend, BackendRuntime>) -> Self {
        Self { default, runtimes }
    }

    pub fn get(&self, backend: Backend) -> Option<&BackendRuntime> {
        self.runtimes.get(&backend)
    }

    pub fn list(&self) -> Vec<Backend> {
        Backend::ALL
            .into_iter()
            .filter(|b| self.runtimes.contains_key(b))
            .collect()
    }
}

pub struct ServerConfig {
    pub env: Env,
    pub host: IpAddr,
    pub port: u16,
    pub public_source: AssetSource,
    pub git_root: Option<PathBuf>,
}

pub struct QuotaServerHandle {
    pub addr: SocketAddr,
    pub url: String,
    pub following_upstream: Option<String>,
    pub following_active: bool,
    page_tx: watch::Sender<Option<String>>,
    shutdown_tx: watch::Sender<bool>,
    backends: Arc<ServerBackends>,
    update_handle: Option<UpdateHandle>,
    server_task: JoinHandle<()>,
}

impl QuotaServerHandle {
    pub fn set_page(&self, id: String) {
        send_page(&self.page_tx, id);
    }

    pub async fn shutdown(self) {
        if let Some(ref updater) = self.update_handle {
            updater.stop().await;
        }
        for rt in self.backends.runtimes.values() {
            rt.poller.stop();
        }
        for rt in self.backends.runtimes.values() {
            rt.cost.stop().await;
        }
        let _ = self.shutdown_tx.send(true);
        let mut task = self.server_task;
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

#[derive(Clone)]
struct RouterState {
    backends: Arc<ServerBackends>,
    assets: Arc<AssetStore>,
    page_rx: watch::Receiver<Option<String>>,
    shutdown_rx: watch::Receiver<bool>,
    heartbeat: Duration,
    lazy_start: bool,
}

pub fn build_router(
    poller: Arc<QuotaPoller>,
    assets: Arc<AssetStore>,
    cost: Arc<CostBridge>,
    page_tx: watch::Sender<Option<String>>,
) -> Router {
    build_router_with_heartbeat(poller, assets, cost, page_tx, HEARTBEAT_DURATION)
}

pub fn build_router_with_heartbeat(
    poller: Arc<QuotaPoller>,
    assets: Arc<AssetStore>,
    cost: Arc<CostBridge>,
    page_tx: watch::Sender<Option<String>>,
    heartbeat: Duration,
) -> Router {
    build_router_multi_with_heartbeat(
        ServerBackends::single(poller.backend(), poller, cost),
        assets,
        page_tx,
        heartbeat,
    )
}

pub fn build_router_multi(
    backends: ServerBackends,
    assets: Arc<AssetStore>,
    page_tx: watch::Sender<Option<String>>,
) -> Router {
    build_router_multi_with_heartbeat(backends, assets, page_tx, HEARTBEAT_DURATION)
}

pub fn build_router_multi_with_heartbeat(
    backends: ServerBackends,
    assets: Arc<AssetStore>,
    page_tx: watch::Sender<Option<String>>,
    heartbeat: Duration,
) -> Router {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    build_router_with_shutdown(
        Arc::new(backends),
        assets,
        page_tx.subscribe(),
        shutdown_rx,
        heartbeat,
        false,
    )
}

fn build_router_with_shutdown(
    backends: Arc<ServerBackends>,
    assets: Arc<AssetStore>,
    page_rx: watch::Receiver<Option<String>>,
    shutdown_rx: watch::Receiver<bool>,
    heartbeat: Duration,
    lazy_start: bool,
) -> Router {
    let state = RouterState {
        backends,
        assets,
        page_rx,
        shutdown_rx,
        heartbeat,
        lazy_start,
    };

    Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/api/backends", get(handle_backends))
        .route("/api/quota", get(handle_quota))
        .route("/api/history", get(handle_history))
        .route("/api/cost", get(handle_cost))
        // Override Axum's implicit HEAD on `get` so HEAD /api/stream never opens an infinite SSE body.
        .route(
            "/api/stream",
            get(handle_stream).head(handle_method_not_allowed),
        )
        .fallback(get(handle_static))
        .with_state(state)
        .layer(middleware::from_fn(pre_route_guard))
}

pub async fn serve(
    cfg: ServerConfig,
    poller: Arc<QuotaPoller>,
    cost: Arc<CostBridge>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> io::Result<QuotaServerHandle> {
    serve_with_intervals(cfg, poller, cost, log, update::FETCH_MS, update::CHECK_MS).await
}

pub async fn serve_with_intervals(
    cfg: ServerConfig,
    poller: Arc<QuotaPoller>,
    cost: Arc<CostBridge>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    fetch_ms: u64,
    check_ms: u64,
) -> io::Result<QuotaServerHandle> {
    let backends = ServerBackends::single(poller.backend(), poller, cost);
    serve_multi_with_intervals(cfg, backends, log, fetch_ms, check_ms).await
}

pub async fn serve_multi(
    cfg: ServerConfig,
    backends: ServerBackends,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> io::Result<QuotaServerHandle> {
    serve_multi_with_intervals(cfg, backends, log, update::FETCH_MS, update::CHECK_MS).await
}

pub async fn serve_multi_with_intervals(
    cfg: ServerConfig,
    backends: ServerBackends,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    fetch_ms: u64,
    check_ms: u64,
) -> io::Result<QuotaServerHandle> {
    let listener = TcpListener::bind((cfg.host, cfg.port))
        .await
        .map_err(|err| {
            if err.kind() == io::ErrorKind::AddrInUse {
                io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "port {} is already in use — another ccquota is probably running.",
                        cfg.port
                    ),
                )
            } else {
                err
            }
        })?;

    let addr = listener.local_addr()?;
    let url = format_url(cfg.host, addr.port());
    let assets = Arc::new(AssetStore::load(cfg.public_source.clone()));
    let (page_tx, page_rx) = watch::channel::<Option<String>>(None);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let backends = Arc::new(backends);

    if let Some(default_rt) = backends.get(backends.default) {
        default_rt.poller.start();
    }

    let update_enabled = cfg.env.ccquota_update.as_deref() != Some("off")
        && matches!(cfg.public_source, AssetSource::Disk(_));
    let update_handle = if update_enabled {
        if let Some(git_root) = cfg.git_root {
            let assets_cb = Arc::clone(&assets);
            let page_tx_cb = page_tx.clone();
            let log_cb = Arc::clone(&log);
            let told_restart = AtomicBool::new(false);

            let handle = update::follow(
                UpdateConfig {
                    root: git_root,
                    fetch_ms,
                    check_ms,
                },
                move |next, previous| {
                    if next.server != previous.server && !told_restart.swap(true, Ordering::Relaxed)
                    {
                        log_cb("the server's code changed; rebuild and restart ccquota to run it");
                    }
                    if next.manifest != previous.manifest {
                        assets_cb.reload_manifest();
                    }
                    if next.page != previous.page || next.manifest != previous.manifest {
                        if next.page != previous.page {
                            log_cb("the page changed; open dashboards reload");
                        }
                        if let Some(page) = next.page {
                            send_page(&page_tx_cb, page);
                        }
                    }
                },
                Arc::clone(&log),
            )
            .await;

            if let Some(initial_page) = handle
                .as_ref()
                .and_then(|h| h.version())
                .and_then(|v| v.page)
            {
                send_page(&page_tx, initial_page);
            }
            handle
        } else {
            None
        }
    } else {
        None
    };

    let following_active = update_handle.is_some();
    let following_upstream = update_handle.as_ref().and_then(|h| h.upstream.clone());

    let router = build_router_with_shutdown(
        Arc::clone(&backends),
        assets,
        page_rx,
        shutdown_rx.clone(),
        HEARTBEAT_DURATION,
        true,
    );

    let mut accept_shutdown = shutdown_rx;
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                if *accept_shutdown.borrow_and_update() {
                    return;
                }
                while accept_shutdown.changed().await.is_ok() {
                    if *accept_shutdown.borrow_and_update() {
                        break;
                    }
                }
            })
            .await;
    });

    Ok(QuotaServerHandle {
        addr,
        url,
        following_upstream,
        following_active,
        page_tx,
        shutdown_tx,
        backends,
        update_handle,
        server_task,
    })
}

pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn format_url(host: IpAddr, port: u16) -> String {
    match host {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

fn send_page(page_tx: &watch::Sender<Option<String>>, id: String) {
    if id.is_empty() {
        return;
    }
    page_tx.send_if_modified(|cur| {
        if cur.as_deref() == Some(id.as_str()) {
            false
        } else {
            *cur = Some(id);
            true
        }
    });
}

async fn pre_route_guard(req: Request<Body>, next: Next) -> Response {
    if !is_local_request(req.headers()) {
        return with_security_headers(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "forbidden" }),
        ));
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return with_security_headers(json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({ "error": "method not allowed" }),
        ));
    }
    with_security_headers(next.run(req).await)
}

fn is_local_request(headers: &HeaderMap) -> bool {
    // Loopback bind alone does not block DNS rebinding; require loopback Host and Origin.
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(host_val) = hosts.next() else {
        return false;
    };
    if hosts.next().is_some() {
        return false;
    }
    let Ok(host_str) = host_val.to_str() else {
        return false;
    };
    let Some(host_name) = parse_host_header(host_str) else {
        return false;
    };
    if !is_loopback_host(host_name) {
        return false;
    }

    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin_val) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Ok(origin_str) = origin_val.to_str() else {
        return false;
    };
    let Ok(parsed) = reqwest::Url::parse(origin_str) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(is_loopback_host)
}

fn parse_host_header(host: &str) -> Option<&str> {
    if host.starts_with('[') {
        let close = host.find(']')?;
        let name = &host[..=close];
        let rest = &host[close + 1..];
        if !rest.is_empty() && !is_valid_port_suffix(rest) {
            return None;
        }
        Some(name)
    } else {
        match host.split_once(':') {
            Some((name, port)) => {
                if !is_valid_port(port) {
                    return None;
                }
                Some(name)
            }
            None => Some(host),
        }
    }
}

fn is_valid_port_suffix(rest: &str) -> bool {
    rest.strip_prefix(':').is_some_and(is_valid_port)
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

fn is_loopback_host(name: &str) -> bool {
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

fn with_security_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_VALUE),
    );
    resp
}

async fn handle_healthz() -> Response {
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }),
    )
}

async fn handle_backends(State(state): State<RouterState>) -> Response {
    let list: Vec<_> = state
        .backends
        .list()
        .into_iter()
        .map(|b| json!({ "id": b.as_str(), "label": b.label() }))
        .collect();
    json_response(
        StatusCode::OK,
        &json!({
            "default": state.backends.default.as_str(),
            "backends": list,
        }),
    )
}

fn resolve_runtime<'a>(
    state: &'a RouterState,
    uri: &Uri,
    start_poller: bool,
) -> Result<&'a BackendRuntime, Response> {
    let backend = match extract_query_param(uri.query(), "backend") {
        None => state.backends.default,
        Some(raw) => match Backend::parse(&raw) {
            Some(b) => b,
            None => {
                return Err(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "bad backend" }),
                ));
            }
        },
    };
    let Some(runtime) = state.backends.get(backend) else {
        return Err(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "bad backend" }),
        ));
    };
    if start_poller && state.lazy_start {
        runtime.poller.start();
    }
    Ok(runtime)
}

async fn handle_quota(State(state): State<RouterState>, uri: Uri) -> Response {
    let runtime = match resolve_runtime(&state, &uri, true) {
        Ok(rt) => rt,
        Err(resp) => return resp,
    };
    json_response(StatusCode::OK, &runtime.poller.snapshot(now_ms()))
}

async fn handle_history(State(state): State<RouterState>, uri: Uri) -> Response {
    let runtime = match resolve_runtime(&state, &uri, true) {
        Ok(rt) => rt,
        Err(resp) => return resp,
    };
    let now = now_ms();
    match extract_query_param(uri.query(), "span") {
        None => json_response(StatusCode::OK, &runtime.poller.history(now)),
        Some(raw_span) => {
            let trimmed = raw_span.trim();
            let Ok(seconds) = trimmed.parse::<f64>() else {
                return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "bad span" }));
            };
            if trimmed.is_empty() || !seconds.is_finite() || seconds <= 0.0 {
                return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "bad span" }));
            }
            json_response(StatusCode::OK, &runtime.poller.history_span(seconds, now))
        }
    }
}

fn extract_query_param(query: Option<&str>, want_key: &str) -> Option<String> {
    let q = query?;
    for part in q.split('&') {
        if part.is_empty() {
            continue;
        }
        let (raw_key, raw_val) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None => (part, ""),
        };
        if decode_query_component(raw_key) == want_key {
            return Some(decode_query_component(raw_val));
        }
    }
    None
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn handle_cost(State(state): State<RouterState>, uri: Uri) -> Response {
    let runtime = match resolve_runtime(&state, &uri, false) {
        Ok(rt) => rt,
        Err(resp) => return resp,
    };
    let payload = runtime.cost.get_cost().await;
    json_response(StatusCode::OK, &payload)
}

async fn handle_method_not_allowed() -> Response {
    json_response(
        StatusCode::METHOD_NOT_ALLOWED,
        &json!({ "error": "method not allowed" }),
    )
}

struct SseStreamState {
    poller: Arc<QuotaPoller>,
    poller_rx: broadcast::Receiver<PollerEvent>,
    page_rx: watch::Receiver<Option<String>>,
    page_open: bool,
    shutdown_rx: watch::Receiver<bool>,
    shutdown_open: bool,
    ping: tokio::time::Interval,
    last_page: Option<String>,
    initial_pending: bool,
}

async fn handle_stream(State(state): State<RouterState>, uri: Uri) -> Response {
    let runtime = match resolve_runtime(&state, &uri, true) {
        Ok(rt) => rt,
        Err(resp) => return resp,
    };
    let poller = Arc::clone(&runtime.poller);
    let poller_rx = poller.subscribe();
    let hb = state.heartbeat.max(Duration::from_millis(1));
    let ping = tokio::time::interval_at(Instant::now() + hb, hb);
    let stream_state = SseStreamState {
        poller,
        poller_rx,
        page_rx: state.page_rx,
        page_open: true,
        shutdown_rx: state.shutdown_rx,
        shutdown_open: true,
        ping,
        last_page: None,
        initial_pending: true,
    };

    let body_stream = stream::unfold(stream_state, |mut st| async move {
        if st.initial_pending {
            st.initial_pending = false;
            let mut out = snapshot_frame(&st.poller);
            let cur_page = st.page_rx.borrow_and_update().clone();
            if let Some(page) = cur_page.filter(|p| !p.is_empty()) {
                out.push_str(&version_frame(&page));
                st.last_page = Some(page);
            }
            return Some((Ok::<Bytes, Infallible>(Bytes::from(out)), st));
        }

        loop {
            if st.shutdown_open && *st.shutdown_rx.borrow() {
                return None;
            }

            tokio::select! {
                res = st.shutdown_rx.changed(), if st.shutdown_open => {
                    match res {
                        Ok(()) => {
                            if *st.shutdown_rx.borrow_and_update() {
                                return None;
                            }
                        }
                        Err(_) => {
                            st.shutdown_open = false;
                        }
                    }
                }
                ev = st.poller_rx.recv() => {
                    match ev {
                        Ok(PollerEvent::Update(_))
                        | Ok(PollerEvent::Error { .. })
                        | Err(broadcast::error::RecvError::Lagged(_)) => {
                            let frame = snapshot_frame(&st.poller);
                            return Some((Ok(Bytes::from(frame)), st));
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
                _ = st.ping.tick() => {
                    return Some((Ok(Bytes::from_static(b"event: ping\ndata: {}\n\n")), st));
                }
                res = st.page_rx.changed(), if st.page_open => {
                    match res {
                        Ok(()) => {
                            let next = st.page_rx.borrow_and_update().clone();
                            if let Some(page) = next.filter(|p| !p.is_empty()) {
                                if st.last_page.as_deref() != Some(page.as_str()) {
                                    let frame = version_frame(&page);
                                    st.last_page = Some(page);
                                    return Some((Ok(Bytes::from(frame)), st));
                                }
                            }
                        }
                        Err(_) => {
                            st.page_open = false;
                        }
                    }
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "internal error" }),
            )
        })
}

fn snapshot_frame(poller: &QuotaPoller) -> String {
    let payload =
        serde_json::to_string(&poller.snapshot(now_ms())).unwrap_or_else(|_| "{}".to_string());
    format!("data: {payload}\n\n")
}

fn version_frame(page: &str) -> String {
    let payload =
        serde_json::to_string(&json!({ "page": page })).unwrap_or_else(|_| "{}".to_string());
    format!("event: version\ndata: {payload}\n\n")
}

async fn handle_static(State(state): State<RouterState>, uri: Uri) -> Response {
    match state.assets.get(uri.path()) {
        Ok(asset) => {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, asset.content_type);
            if let Some(cc) = asset.cache_control {
                builder = builder.header(header::CACHE_CONTROL, cc);
            }
            builder.body(Body::from(asset.bytes)).unwrap_or_else(|_| {
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": "internal error" }),
                )
            })
        }
        Err(AssetError::Forbidden) => {
            json_response(StatusCode::FORBIDDEN, &json!({ "error": "forbidden" }))
        }
        Err(AssetError::BadRequest) => {
            json_response(StatusCode::BAD_REQUEST, &json!({ "error": "bad request" }))
        }
        Err(AssetError::NotFound) => {
            json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" }))
        }
    }
}

fn json_response<T: serde::Serialize>(status: StatusCode, body: &T) -> Response {
    match serde_json::to_vec(body) {
        Ok(bytes) => (
            status,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            )],
            bytes,
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            )],
            br#"{"error":"internal error"}"#.to_vec(),
        )
            .into_response(),
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}
