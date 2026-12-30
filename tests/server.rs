use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::Utc;
use http_body_util::BodyExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tower::ServiceExt;

use ccquota::assets::{AssetSource, AssetStore, WEATHER_EMPTY};
use ccquota::cost::CostBridge;
use ccquota::fit::HISTORY_CAPACITY;
use ccquota::paths::Env;
use ccquota::poller::{PollerConfig, QuotaFetcher, QuotaPoller};
use ccquota::server::{
    build_router, build_router_with_heartbeat, serve, serve_multi, serve_with_intervals,
    BackendRuntime, ServerBackends, ServerConfig, HEARTBEAT_DURATION,
};
use ccquota::types::Backend;
use ccquota::usage::{normalize, PlanInfo, Quota, UsageError};

const EXPECTED_CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

struct MockFetcher {
    next: Mutex<Result<Quota, UsageError>>,
}

impl MockFetcher {
    fn ok(percent: f64, now_ms: i64) -> Arc<Self> {
        let raw = serde_json::json!({
            "seven_day": {
                "utilization": percent,
                "resets_at": "2099-01-01T00:00:00.000Z"
            }
        });
        let quota = normalize(
            Some(&raw),
            PlanInfo {
                subscription_type: Some("max".to_string()),
                rate_limit_tier: Some("default_claude_max_20x".to_string()),
            },
            false,
            now_ms,
        );
        Arc::new(Self {
            next: Mutex::new(Ok(quota)),
        })
    }

    fn err(code: &'static str, detail: &str) -> Arc<Self> {
        Arc::new(Self {
            next: Mutex::new(Err(UsageError {
                code,
                message: detail.to_string(),
                status: None,
                retry_after_seconds: None,
            })),
        })
    }
}

#[async_trait::async_trait]
impl QuotaFetcher for MockFetcher {
    async fn fetch(&self, _env: &Env) -> Result<Quota, UsageError> {
        self.next.lock().unwrap().clone()
    }
}

fn sandbox_env(dir: &Path) -> Env {
    Env {
        home: dir.join("home"),
        cwd: dir.to_path_buf(),
        xdg_cache_home: Some(dir.join("cache")),
        xdg_state_home: Some(dir.join("state")),
        claude_config_dir: Some(dir.join("claude")),
        ccquota_credentials_path: Some(dir.join("claude/.credentials.json")),
        ccquota_statusline: Some("off".to_string()),
        ccquota_update: Some("off".to_string()),
        ..Env::default()
    }
}

fn fake_ccusage(dir: &Path) -> PathBuf {
    let path = dir.join("fake-ccusage");
    std::fs::write(
        &path,
        "#!/bin/sh\nprintf '{\"daily\":[{\"date\":\"2099-01-01\",\"totalCost\":2.5,\"modelBreakdowns\":[{\"modelName\":\"claude-sonnet-4\",\"cost\":2.5}]}]}'\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn assert_security_headers(headers: &axum::http::HeaderMap) {
    assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(headers.get("referrer-policy").unwrap(), "no-referrer");
    assert_eq!(
        headers.get("content-security-policy").unwrap(),
        EXPECTED_CSP
    );
}

fn repo_public_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("public")
}

fn sha8(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)[..8].to_string()
}

async fn raw_http_get(
    port: u16,
    raw_path: &str,
    host_header: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let req =
        format!("GET {raw_path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut raw))
        .await
        .unwrap()
        .unwrap();

    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = String::from_utf8_lossy(&raw[..sep]);
    let body = raw[sep + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, headers, body)
}

#[tokio::test]
async fn pre_routing_guards_enforce_loopback_host_origin_methods_head_stream_and_security_headers()
{
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let now_ms = Utc::now().timestamp_millis();
    let poller = Arc::new(QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 120_000,
            capacity: HISTORY_CAPACITY,
        },
        MockFetcher::ok(33.0, now_ms),
    ));
    let assets = Arc::new(AssetStore::load(AssetSource::Disk(repo_public_dir())));
    let cost = Arc::new(CostBridge::new(fake_ccusage(tmp.path())));
    let (page_tx, _) = watch::channel(None);
    let app = build_router(poller, assets, cost, page_tx);

    for bad_host in [
        None,
        Some("evil.example"),
        Some("evil.example:8787"),
        Some("127.0.0.1.evil.example"),
        Some("[::1]evil"),
    ] {
        let mut builder = Request::builder().method(Method::GET).uri("/healthz");
        if let Some(h) = bad_host {
            builder = builder.header("host", h);
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "host={bad_host:?}");
        assert_security_headers(resp.headers());
    }

    for good_host in [
        "127.0.0.1",
        "127.0.0.1:8787",
        "localhost",
        "localhost:8787",
        "[::1]",
        "[::1]:8787",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/healthz")
                    .header("host", good_host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "host={good_host}");
        assert_security_headers(resp.headers());
    }

    for bad_origin in [
        "https://evil.example",
        "null",
        "not-a-url",
        "file:///etc/passwd",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/quota")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", bad_origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "origin={bad_origin}");
        assert_security_headers(resp.headers());
    }

    for good_origin in [
        "http://127.0.0.1:8787",
        "http://localhost:8787",
        "http://[::1]:8787",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/healthz")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", good_origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "origin={good_origin}");
    }

    for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri("/unknown-route")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "method={method}"
        );
        assert_security_headers(resp.headers());
    }

    let head_stream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/api/stream")
                .header("host", "127.0.0.1:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head_stream.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_security_headers(head_stream.headers());

    let head_health = app
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/healthz")
                .header("host", "127.0.0.1:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head_health.status(), StatusCode::OK);
    let body = head_health.into_body().collect().await.unwrap().to_bytes();
    assert!(body.is_empty());
}

#[tokio::test]
async fn endpoints_serve_healthz_sanitized_quota_history_span_and_cost() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());

    let poller_err = Arc::new(QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 120_000,
            capacity: HISTORY_CAPACITY,
        },
        MockFetcher::err(
            "ENOCREDS",
            "Missing /Users/secret_home/.claude/.credentials.json",
        ),
    ));
    poller_err.tick_once().await;

    let assets = Arc::new(AssetStore::load(AssetSource::Disk(repo_public_dir())));
    let cost = Arc::new(CostBridge::new(fake_ccusage(tmp.path())));
    let (page_tx, _) = watch::channel(None);
    let app_err = build_router(
        Arc::clone(&poller_err),
        Arc::clone(&assets),
        Arc::clone(&cost),
        page_tx,
    );

    let health_resp = app_err
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: Value =
        serde_json::from_slice(&health_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(
        health_json,
        serde_json::json!({ "ok": true, "version": "0.1.0" })
    );

    let quota_resp = app_err
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/quota")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let quota_json: Value =
        serde_json::from_slice(&quota_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(quota_json["lastError"]["code"], "ENOCREDS");
    assert_eq!(
        quota_json["lastError"]["message"],
        "Credentials file is missing or unreadable."
    );
    assert!(!quota_json.to_string().contains("secret_home"));

    let hist_resp = app_err
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/history")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hist_resp.status(), StatusCode::OK);
    let hist_json: Value =
        serde_json::from_slice(&hist_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let hist_obj = hist_json.as_object().unwrap();
    assert!(!hist_obj.contains_key("spanSeconds"));
    assert!(!hist_obj.contains_key("keptFrom"));

    let span_empty_resp = app_err
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/history?span=3600")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(span_empty_resp.status(), StatusCode::OK);
    let span_empty_json: Value = serde_json::from_slice(
        &span_empty_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    let span_obj = span_empty_json.as_object().unwrap();
    assert_eq!(
        span_obj.get("spanSeconds").and_then(Value::as_f64),
        Some(3600.0)
    );
    assert_eq!(span_obj.get("keptFrom"), Some(&Value::Null));

    for bad_uri in [
        "/api/history?span=0",
        "/api/history?span=-10",
        "/api/history?span=NaN",
        "/api/history?span=inf",
        "/api/history?span=abc",
        "/api/history?span=",
        "/api/history?span",
    ] {
        let bad_resp = app_err
            .clone()
            .oneshot(
                Request::builder()
                    .uri(bad_uri)
                    .header("host", "127.0.0.1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
    }

    let cost_resp = app_err
        .oneshot(
            Request::builder()
                .uri("/api/cost")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cost_resp.status(), StatusCode::OK);
    let cost_json: Value =
        serde_json::from_slice(&cost_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(cost_json["sevenDayTotal"], 2.5);
}

#[tokio::test]
async fn sse_stream_emits_initial_snapshot_fifteen_second_ping_and_deduped_version_frames() {
    assert_eq!(HEARTBEAT_DURATION, Duration::from_secs(15));
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let now_ms = Utc::now().timestamp_millis();
    let poller = Arc::new(QuotaPoller::new(
        PollerConfig {
            env,
            interval_ms: 120_000,
            capacity: HISTORY_CAPACITY,
        },
        MockFetcher::ok(42.0, now_ms),
    ));
    let assets = Arc::new(AssetStore::load(AssetSource::Embedded));
    let cost = Arc::new(CostBridge::new("ccusage"));
    let (page_tx, _) = watch::channel::<Option<String>>(None);
    let app = build_router_with_heartbeat(
        Arc::clone(&poller),
        assets,
        cost,
        page_tx.clone(),
        Duration::from_millis(60),
    );

    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(
        resp1.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    assert_eq!(resp1.headers().get("cache-control").unwrap(), "no-cache");
    assert_eq!(resp1.headers().get("x-accel-buffering").unwrap(), "no");
    assert_security_headers(resp1.headers());

    let mut body1 = resp1.into_body();
    let first_chunk = body1.frame().await.unwrap().unwrap().into_data().unwrap();
    let first_str = std::str::from_utf8(&first_chunk).unwrap();
    assert!(first_str.starts_with("data: {"));
    assert!(
        !first_str.contains("event: version"),
        "no version frame before a page version is set"
    );

    let ping_chunk = tokio::time::timeout(Duration::from_secs(1), body1.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert_eq!(&ping_chunk[..], b"event: ping\ndata: {}\n\n");

    let (page_tx2, _) = watch::channel::<Option<String>>(None);
    let app2 = build_router(
        Arc::clone(&poller),
        Arc::new(AssetStore::load(AssetSource::Embedded)),
        Arc::new(CostBridge::new("ccusage")),
        page_tx2.clone(),
    );
    let mut body1 = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .into_body();
    let _ = body1.frame().await.unwrap().unwrap();

    page_tx2.send(Some("a1".to_string())).unwrap();
    let v_a1 = body1.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&v_a1[..], b"event: version\ndata: {\"page\":\"a1\"}\n\n");

    let resp2 = app2
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let mut body2 = resp2.into_body();
    let init2 = body2.frame().await.unwrap().unwrap().into_data().unwrap();
    let init2_str = std::str::from_utf8(&init2).unwrap();
    assert!(init2_str.contains("event: version\ndata: {\"page\":\"a1\"}\n\n"));

    page_tx2.send(Some("a1".to_string())).unwrap();
    page_tx2.send(Some("b2".to_string())).unwrap();

    let next1 = body1.frame().await.unwrap().unwrap().into_data().unwrap();
    let next2 = body2.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&next1[..], b"event: version\ndata: {\"page\":\"b2\"}\n\n");
    assert_eq!(&next2[..], b"event: version\ndata: {\"page\":\"b2\"}\n\n");
}

#[tokio::test]
async fn server_serves_cove_manifest_types_caching_degrades_on_bad_manifest_and_hardens_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let now_ms = Utc::now().timestamp_millis();
    let poller = Arc::new(QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 120_000,
            capacity: HISTORY_CAPACITY,
        },
        MockFetcher::ok(10.0, now_ms),
    ));
    let cost = Arc::new(CostBridge::new(fake_ccusage(tmp.path())));
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_| {});

    let pub_dir = repo_public_dir();
    let manifest_raw = std::fs::read(pub_dir.join("weather/manifest.json")).unwrap();
    let manifest: Value = serde_json::from_slice(&manifest_raw).unwrap();
    let files = manifest["files"].as_object().unwrap();
    let (glb_name, glb_meta) = files.iter().find(|(n, _)| n.ends_with(".glb")).unwrap();
    let (webp_name, webp_meta) = files.iter().find(|(n, _)| n.ends_with(".webp")).unwrap();

    let handle = serve(
        ServerConfig {
            env: env.clone(),
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            public_source: AssetSource::Disk(pub_dir.clone()),
            git_root: None,
        },
        Arc::clone(&poller),
        Arc::clone(&cost),
        Arc::clone(&log),
    )
    .await
    .unwrap();
    let port = handle.addr.port();

    let (st_list, h_list, b_list) = raw_http_get(port, "/weather/manifest.json", "127.0.0.1").await;
    assert_eq!(st_list, 200);
    assert!(h_list["content-type"].starts_with("application/json"));
    assert_eq!(h_list["cache-control"], "no-cache");
    assert_eq!(serde_json::from_slice::<Value>(&b_list).unwrap(), manifest);

    let (st_glb, h_glb, b_glb) =
        raw_http_get(port, &format!("/weather/{glb_name}"), "127.0.0.1").await;
    assert_eq!(st_glb, 200);
    assert_eq!(h_glb["content-type"], "model/gltf-binary");
    assert_eq!(h_glb["cache-control"], "max-age=31536000, immutable");
    assert_eq!(b_glb.len() as u64, glb_meta["bytes"].as_u64().unwrap());
    assert_eq!(h_glb["content-security-policy"], EXPECTED_CSP);

    let expected_sha = webp_meta["sha"].as_str().unwrap();
    let (st_webp, h_webp, b_webp) =
        raw_http_get(port, &format!("/weather/{webp_name}"), "127.0.0.1").await;
    assert_eq!(st_webp, 200);
    assert_eq!(h_webp["content-type"], "image/webp");
    assert_eq!(h_webp["cache-control"], "max-age=31536000, immutable");
    assert_eq!(sha8(&b_webp), expected_sha);

    let (st_ver, _, b_ver) = raw_http_get(
        port,
        &format!("/weather/{webp_name}?v={expected_sha}"),
        "127.0.0.1",
    )
    .await;
    assert_eq!(st_ver, 200);
    assert_eq!(sha8(&b_ver), expected_sha);

    let (st_wx, h_wx, b_wx) = raw_http_get(port, "/weather/wx.js", "127.0.0.1").await;
    assert_eq!(st_wx, 200);
    assert_eq!(h_wx["content-type"], "text/javascript; charset=utf-8");
    assert_eq!(h_wx["cache-control"], "no-cache");
    assert_eq!(h_wx["x-content-type-options"], "nosniff");
    assert_eq!(b_wx, std::fs::read(pub_dir.join("weather/wx.js")).unwrap());
    assert_eq!(
        raw_http_get(port, "/weather/wx.js?v=1", "127.0.0.1")
            .await
            .0,
        200
    );

    for rejected in [
        "/weather/x.glb".to_string(),
        "/weather/../src/server.rs".to_string(),
        "/weather/%2e%2e/Cargo.toml".to_string(),
        "/weather/".to_string(),
        "/weather".to_string(),
        "/weather/README.md".to_string(),
        "/weather/LICENSE.txt".to_string(),
        format!("/weather/{}", glb_name.to_uppercase()),
        format!("/weather//{glb_name}"),
        format!("/weather/{glb_name}%00"),
        "/weather/WX.js".to_string(),
        "/weather/wx.js/".to_string(),
        "/weather/wx.mjs".to_string(),
        "/wx.js".to_string(),
        "/weather/wx.js%00".to_string(),
    ] {
        assert_eq!(
            raw_http_get(port, &rejected, "127.0.0.1").await.0,
            404,
            "path={rejected}"
        );
    }

    handle.shutdown().await;

    for variant in [
        None,
        Some(r#"{"v":1,"files":"#),
        Some(r#"{"v":1,"files":[]}"#),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let disk_pub = dir.path().join("public");
        std::fs::create_dir_all(&disk_pub).unwrap();
        std::fs::write(disk_pub.join("index.html"), b"<!doctype html>").unwrap();
        if let Some(body) = variant {
            std::fs::create_dir_all(disk_pub.join("weather")).unwrap();
            std::fs::write(disk_pub.join("weather/manifest.json"), body).unwrap();
        }
        let h = serve(
            ServerConfig {
                env: env.clone(),
                host: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                public_source: AssetSource::Disk(disk_pub.clone()),
                git_root: None,
            },
            Arc::clone(&poller),
            Arc::clone(&cost),
            Arc::clone(&log),
        )
        .await
        .unwrap();
        let p = h.addr.port();
        let (st_m, hm, bm) = raw_http_get(p, "/weather/manifest.json", "127.0.0.1").await;
        assert_eq!(st_m, 200);
        assert_eq!(hm["cache-control"], "no-cache");
        assert_eq!(bm, WEATHER_EMPTY.as_bytes());
        assert_eq!(raw_http_get(p, "/", "127.0.0.1").await.0, 200);
        assert_eq!(
            raw_http_get(p, &format!("/weather/{glb_name}"), "127.0.0.1")
                .await
                .0,
            404
        );
        assert_eq!(raw_http_get(p, "/weather/wx.js", "127.0.0.1").await.0, 404);

        let extra = dir.path().join("hardlink.html");
        std::fs::hard_link(disk_pub.join("index.html"), &extra).unwrap();
        assert_eq!(raw_http_get(p, "/", "127.0.0.1").await.0, 403);
        h.shutdown().await;
    }
}

#[tokio::test]
async fn git_follow_live_reloads_manifest_emits_sse_version_and_embedded_mode_disables_git_follow()
{
    let tmp = tempfile::tempdir().unwrap();
    let gitconfig = tmp.path().join("gitconfig");
    std::fs::write(
        &gitconfig,
        "[user]\n\tname = test\n\temail = test@example.invalid\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n",
    )
    .unwrap();
    let run_git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("public/weather/cove")).unwrap();
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.name", "test"]);
    run_git(&repo, &["config", "user.email", "test@example.invalid"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);

    std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    std::fs::write(repo.join("Cargo.lock"), "# lock\n").unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub const V: u32 = 1;\n").unwrap();
    std::fs::write(repo.join("public/index.html"), "<p>v1</p>").unwrap();
    std::fs::write(
        repo.join("public/weather/manifest.json"),
        "{\"v\":1,\"files\":{}}\n",
    )
    .unwrap();
    std::fs::write(repo.join("public/weather/cove/new.webp"), b"webp-data").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-qm", "init"]);

    let mut env = sandbox_env(tmp.path());
    env.ccquota_update = None;
    let now_ms = Utc::now().timestamp_millis();
    let poller = Arc::new(QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 120_000,
            capacity: HISTORY_CAPACITY,
        },
        MockFetcher::ok(20.0, now_ms),
    ));
    let cost = Arc::new(CostBridge::new(fake_ccusage(tmp.path())));
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let logs_cb = Arc::clone(&logs);

    let handle = serve_with_intervals(
        ServerConfig {
            env: env.clone(),
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            public_source: AssetSource::Disk(repo.join("public")),
            git_root: Some(repo.clone()),
        },
        Arc::clone(&poller),
        Arc::clone(&cost),
        Arc::new(move |msg: &str| logs_cb.lock().unwrap().push(msg.to_string())),
        60_000,
        30,
    )
    .await
    .unwrap();
    assert!(handle.following_active);
    let port = handle.addr.port();

    let mut sse_sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    sse_sock
        .write_all(b"GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(
        raw_http_get(port, "/weather/cove/new.webp", "127.0.0.1")
            .await
            .0,
        404
    );

    std::fs::write(
        repo.join("public/weather/manifest.json"),
        "{\"v\":1,\"files\":{\"cove/new.webp\":{\"bytes\":9}}}\n",
    )
    .unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub const V: u32 = 2;\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(
        &repo,
        &["commit", "-qm", "add cove asset and server change"],
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if raw_http_get(port, "/weather/cove/new.webp", "127.0.0.1")
            .await
            .0
            == 200
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for manifest live reload"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let mut sse_buf = vec![0u8; 4096];
    let mut collected = String::new();
    while !collected.contains("event: version") || collected.matches("event: version").count() < 2 {
        let n = tokio::time::timeout(Duration::from_secs(3), sse_sock.read(&mut sse_buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        collected.push_str(&String::from_utf8_lossy(&sse_buf[..n]));
    }

    let recorded_logs = logs.lock().unwrap().clone();
    assert!(recorded_logs
        .iter()
        .any(|l| l == "the server's code changed; rebuild and restart ccquota to run it"));
    assert!(recorded_logs
        .iter()
        .any(|l| l == "the page changed; open dashboards reload"));

    let shut_start = std::time::Instant::now();
    handle.shutdown().await;
    assert!(shut_start.elapsed() < Duration::from_secs(2));

    let standalone = serve(
        ServerConfig {
            env,
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            public_source: AssetSource::Embedded,
            git_root: None,
        },
        poller,
        cost,
        Arc::new(|_| {}),
    )
    .await
    .unwrap();
    assert!(!standalone.following_active);
    assert_eq!(standalone.following_upstream, None);
    let sp = standalone.addr.port();
    assert_eq!(raw_http_get(sp, "/", "127.0.0.1").await.0, 200);
    assert_eq!(
        raw_http_get(sp, "/weather/manifest.json", "127.0.0.1")
            .await
            .0,
        200
    );
    assert_eq!(raw_http_get(sp, "/weather/wx.js", "127.0.0.1").await.0, 200);
    assert_eq!(
        raw_http_get(sp, "/weather/README.md", "127.0.0.1").await.0,
        404
    );

    let dup = serve(
        ServerConfig {
            env: sandbox_env(tmp.path()),
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: sp,
            public_source: AssetSource::Embedded,
            git_root: None,
        },
        Arc::new(QuotaPoller::new(
            PollerConfig {
                env: sandbox_env(tmp.path()),
                interval_ms: 120_000,
                capacity: HISTORY_CAPACITY,
            },
            MockFetcher::ok(1.0, now_ms),
        )),
        Arc::new(CostBridge::new("ccusage")),
        Arc::new(|_| {}),
    )
    .await;
    let dup_err = match dup {
        Ok(_) => panic!("expected EADDRINUSE on occupied port {sp}"),
        Err(err) => err,
    };
    assert_eq!(dup_err.kind(), std::io::ErrorKind::AddrInUse);
    assert!(dup_err
        .to_string()
        .contains(&format!("port {sp} is already in use")));

    standalone.shutdown().await;
}

struct CountingMockFetcher {
    calls: Arc<AtomicUsize>,
    quota: Quota,
    acct: &'static str,
}

#[async_trait::async_trait]
impl QuotaFetcher for CountingMockFetcher {
    async fn fetch(&self, _env: &Env) -> Result<Quota, UsageError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.quota.clone())
    }

    fn account_key(&self, _env: &Env) -> String {
        self.acct.to_string()
    }
}

#[tokio::test]
async fn multi_backend_routes_expose_backends_list_validate_query_and_lazy_start_pollers() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let now_ms = Utc::now().timestamp_millis();

    let mk_quota = |pct: f64| {
        let raw = serde_json::json!({
            "seven_day": { "utilization": pct, "resets_at": "2099-01-01T00:00:00.000Z" }
        });
        normalize(Some(&raw), PlanInfo::default(), false, now_ms)
    };

    let claude_calls = Arc::new(AtomicUsize::new(0));
    let agy_calls = Arc::new(AtomicUsize::new(0));
    let codex_calls = Arc::new(AtomicUsize::new(0));

    let ccusage_bin = fake_ccusage(tmp.path());
    let mut runtimes = HashMap::new();
    for (backend, calls, pct, acct) in [
        (
            Backend::Claude,
            Arc::clone(&claude_calls),
            11.0,
            "acct_claude",
        ),
        (Backend::Agy, Arc::clone(&agy_calls), 22.0, "acct_agy"),
        (Backend::Codex, Arc::clone(&codex_calls), 33.0, "acct_codex"),
    ] {
        let poller = Arc::new(QuotaPoller::new_for_backend(
            PollerConfig {
                env: env.clone(),
                interval_ms: 120_000,
                capacity: HISTORY_CAPACITY,
            },
            backend,
            Arc::new(CountingMockFetcher {
                calls,
                quota: mk_quota(pct),
                acct,
            }),
        ));
        let cost = Arc::new(CostBridge::for_backend(ccusage_bin.clone(), backend));
        runtimes.insert(backend, BackendRuntime { poller, cost });
    }

    let handle = serve_multi(
        ServerConfig {
            env,
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            public_source: AssetSource::Embedded,
            git_root: None,
        },
        ServerBackends::new(Backend::Agy, runtimes),
        Arc::new(|_| {}),
    )
    .await
    .unwrap();
    let port = handle.addr.port();

    // Wait briefly for eager default (agy) poller tick.
    tokio::time::timeout(Duration::from_secs(2), async {
        while agy_calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    // Non-default pollers must not start until requested.
    assert_eq!(claude_calls.load(Ordering::SeqCst), 0);
    assert_eq!(codex_calls.load(Ordering::SeqCst), 0);

    let (st_b, _, body_b) = raw_http_get(port, "/api/backends", "127.0.0.1").await;
    assert_eq!(st_b, 200);
    let backends_json: Value = serde_json::from_slice(&body_b).unwrap();
    assert_eq!(backends_json["default"], "agy");
    assert_eq!(backends_json["backends"].as_array().unwrap().len(), 3);

    // Default /api/quota routes to agy.
    let (st_q, _, body_q) = raw_http_get(port, "/api/quota", "127.0.0.1").await;
    assert_eq!(st_q, 200);
    let q_json: Value = serde_json::from_slice(&body_q).unwrap();
    assert_eq!(q_json["backend"], "agy");
    assert_eq!(q_json["limits"][1]["percent"], 22.0);

    // Unknown backend returns 400 on every backend-aware API route.
    for bad in [
        "/api/quota?backend=bogus",
        "/api/history?backend=bogus",
        "/api/cost?backend=bogus",
        "/api/stream?backend=bogus",
    ] {
        let (st, _, body) = raw_http_get(port, bad, "127.0.0.1").await;
        assert_eq!(st, 400, "path={bad}");
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["error"], "bad backend");
    }

    // Requesting ?backend=codex lazily starts Codex poller without touching Claude.
    let (st_cx, _, body_cx) = raw_http_get(port, "/api/quota?backend=codex", "127.0.0.1").await;
    assert_eq!(st_cx, 200);
    let cx_json: Value = serde_json::from_slice(&body_cx).unwrap();
    assert_eq!(cx_json["backend"], "codex");
    tokio::time::timeout(Duration::from_secs(2), async {
        while codex_calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(claude_calls.load(Ordering::SeqCst), 0);

    // /api/cost?backend=agy reports EUNSUPPORTED cleanly.
    let (st_cost, _, body_cost) = raw_http_get(port, "/api/cost?backend=agy", "127.0.0.1").await;
    assert_eq!(st_cost, 200);
    let cost_json: Value = serde_json::from_slice(&body_cost).unwrap();
    assert_eq!(cost_json["error"]["code"], "EUNSUPPORTED");

    handle.shutdown().await;
}
