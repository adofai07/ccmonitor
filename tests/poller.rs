use std::fs::{self, FileTimes};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ccquota::fit::HISTORY_CAPACITY;
use ccquota::paths::{cache_dir, sha256_prefix, Env};
use ccquota::poller::{
    HttpQuotaFetcher, PollerConfig, PollerEvent, QuotaFetcher, QuotaPoller, DEFAULT_INTERVAL_MS,
};
use ccquota::statusline::{report_path, FRESH_MS};
use ccquota::types::{format_iso_ms, Report, ReportLimit, ReportLimits};
use ccquota::usage::{normalize, PlanInfo, Quota, UsageError};
use serde_json::{json, Value};

const UUID_A: &str = "11111111-aaaa-4111-8111-111111111111";
const UUID_B: &str = "22222222-bbbb-4222-8222-222222222222";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn sandbox_env(root: &Path) -> Env {
    let home = root.join("home");
    let cache = root.join("cache");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::write(
        home.join(".claude.json"),
        json!({ "oauthAccount": { "accountUuid": UUID_A } }).to_string(),
    )
    .unwrap();
    Env {
        home,
        cwd: root.to_path_buf(),
        xdg_cache_home: Some(cache),
        ..Env::default()
    }
}

fn sample_quota(session_pct: f64, weekly_pct: f64, at_ms: i64) -> Quota {
    let reset = format_iso_ms(at_ms + 3 * 86_400_000);
    normalize(
        Some(&json!({
            "five_hour": { "utilization": session_pct, "resets_at": reset },
            "seven_day": { "utilization": weekly_pct, "resets_at": reset }
        })),
        PlanInfo {
            subscription_type: Some("max".to_string()),
            rate_limit_tier: Some("default_claude_max_20x".to_string()),
        },
        false,
        at_ms,
    )
}

type FetchFn = dyn Fn(&Env) -> Result<Quota, UsageError> + Send + Sync;

struct FnFetcher(Box<FetchFn>);

fn mock_fetcher(
    f: impl Fn(&Env) -> Result<Quota, UsageError> + Send + Sync + 'static,
) -> Arc<dyn QuotaFetcher> {
    Arc::new(FnFetcher(Box::new(f)))
}

#[async_trait::async_trait]
impl QuotaFetcher for FnFetcher {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError> {
        (self.0)(env)
    }
}

#[tokio::test]
async fn start_and_stop_schedule_ticks_with_jitter_and_default_120s_constant() {
    assert_eq!(DEFAULT_INTERVAL_MS, 120_000);

    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let times: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
    let times_clone = Arc::clone(&times);

    let poller = QuotaPoller::new(
        PollerConfig {
            env,
            interval_ms: 120,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| {
            times_clone.lock().unwrap().push(Instant::now());
            Ok(sample_quota(10.0, 25.0, now_ms()))
        }),
    );

    poller.start();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if times.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    poller.stop();

    let count_at_stop = times.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(times.lock().unwrap().len(), count_at_stop);

    let recorded = times.lock().unwrap().clone();
    for pair in recorded.windows(2) {
        let gap_ms = pair[1].duration_since(pair[0]).as_millis();
        assert!(
            (90..=260).contains(&gap_ms),
            "unexpected tick gap {gap_ms}ms for 120ms ±10% interval"
        );
    }
}

#[tokio::test]
async fn request_floor_coordinates_across_pollers_and_reaps_5s_stale_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let dir = cache_dir(&env);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_1 = Arc::clone(&calls);
    let poller_1 = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 360,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| {
            calls_1.fetch_add(1, Ordering::SeqCst);
            Ok(sample_quota(5.0, 15.0, now_ms()))
        }),
    );

    let calls_2 = Arc::clone(&calls);
    let poller_2 = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 360,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| {
            calls_2.fetch_add(1, Ordering::SeqCst);
            Ok(sample_quota(6.0, 16.0, now_ms()))
        }),
    );

    poller_1.tick_once().await;
    assert!(dir.join("last-request").exists());

    let started = Instant::now();
    poller_2.tick_once().await;
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(140),
        "expected ~180ms cross-process floor, waited only {waited:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    fs::remove_file(dir.join("last-request")).unwrap();
    let lock_path = dir.join("last-request.lock");
    let lock_file = fs::File::create(&lock_path).unwrap();
    let stale_time = SystemTime::now() - Duration::from_secs(6);
    lock_file
        .set_times(FileTimes::new().set_modified(stale_time))
        .unwrap();
    drop(lock_file);

    let poller_3 = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| Ok(sample_quota(7.0, 17.0, now_ms()))),
    );
    poller_3.tick_once().await;
    assert!(!lock_path.exists(), "stale lock (>5s) must be reaped");
    assert!(dir.join("last-request").exists());
}

#[tokio::test]
async fn backoff_file_clamps_until_sanitizes_errors_and_clears_on_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let account = sha256_prefix(UUID_A, 12);
    let backoff_file = cache_dir(&env).join(format!("backoff-{account}.json"));

    let rate_poller = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(|_| {
            Err(UsageError {
                code: "ERATE",
                message: "Usage endpoint is rate limited.".to_string(),
                status: Some(429),
                retry_after_seconds: Some(3_600.0),
            })
        }),
    );
    let before = now_ms();
    rate_poller.tick_once().await;

    let saved: Value = serde_json::from_slice(&fs::read(&backoff_file).unwrap()).unwrap();
    let until = saved["until"].as_i64().unwrap();
    assert!(
        until <= before + 905_000 && until >= before + 895_000,
        "expected Retry-After 3600s clamped to 900s, got delta {}",
        until - before
    );

    let doctored = json!({
        "until": now_ms() + 99_999_999i64,
        "failures": 9,
        "error": { "code": "ENOCREDS", "message": "/Users/leaked-secret/.credentials.json" },
        "since": now_ms() - 10_000
    });
    fs::write(&backoff_file, doctored.to_string()).unwrap();

    let inherited = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(|_| Ok(sample_quota(1.0, 2.0, now_ms()))),
    );
    let snap = inherited.snapshot(now_ms());
    assert!(snap.stale);
    let last_err = snap.last_error.unwrap();
    assert_eq!(last_err.code, "ENOCREDS");
    assert_eq!(
        last_err.message,
        "Credentials file is missing or unreadable."
    );

    let short_backoff = json!({
        "until": now_ms() + 80,
        "failures": 1,
        "error": { "code": "ENET", "message": "Cannot reach api.anthropic.com." },
        "since": now_ms() - 1_000
    });
    fs::write(&backoff_file, short_backoff.to_string()).unwrap();
    let _ = fs::remove_file(cache_dir(&env).join("last-request"));

    let recovering = QuotaPoller::new(
        PollerConfig {
            env,
            interval_ms: 100,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(|_| Ok(sample_quota(12.0, 34.0, now_ms()))),
    );
    recovering.tick_once().await;
    assert!(!backoff_file.exists(), "good poll must clear backoff file");
    let recovered_snap = recovering.snapshot(now_ms());
    assert!(!recovered_snap.stale);
    assert!(recovered_snap.has_data);
    assert_eq!(recovered_snap.last_error, None);
}

#[test]
fn history_jsonl_compacts_to_14400_skips_corrupt_lines_and_shapes_span_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let account = sha256_prefix(UUID_A, 12);
    let history_file = cache_dir(&env).join(format!("history-{account}.jsonl"));

    let empty_poller = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(|_| Ok(sample_quota(1.0, 2.0, now_ms()))),
    );
    let t_now = now_ms();
    let no_span_json = serde_json::to_value(empty_poller.history(t_now)).unwrap();
    assert!(no_span_json.get("spanSeconds").is_none());
    assert!(no_span_json.get("keptFrom").is_none());

    let empty_span_json = serde_json::to_value(empty_poller.history_span(3_600.0, t_now)).unwrap();
    assert_eq!(empty_span_json.get("spanSeconds"), Some(&json!(3_600.0)));
    assert_eq!(empty_span_json.get("keptFrom"), Some(&Value::Null));

    let base_t = t_now - 15_000 * 1_000;
    let mut raw_lines = String::new();
    raw_lines.push_str("{corrupt json line\n");
    raw_lines.push_str("{\"t\":\"bad\",\"p\":[1,2,3]}\n");
    raw_lines.push_str("{\"t\":123,\"p\":\"not-array\"}\n");
    for i in 0..14_500 {
        let t = base_t + (i as i64) * 1_000;
        raw_lines.push_str(&format!("{{\"t\":{t},\"p\":[10.0,20.0,null]}}\n"));
    }
    fs::create_dir_all(history_file.parent().unwrap()).unwrap();
    fs::write(&history_file, raw_lines).unwrap();

    let compacted_poller = QuotaPoller::new(
        PollerConfig {
            env,
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: 360,
        },
        mock_fetcher(|_| Ok(sample_quota(1.0, 2.0, now_ms()))),
    );
    assert_eq!(compacted_poller.history(t_now).samples.len(), 360);
    let full_span = compacted_poller.history_span(100_000_000.0, t_now);
    assert_eq!(full_span.samples.len(), 14_400);
    assert_eq!(
        full_span.span.unwrap().kept_from,
        Some(base_t + 100 * 1_000)
    );

    let on_disk_lines = fs::read_to_string(&history_file)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .count();
    assert_eq!(on_disk_lines, 14_400);
}

#[tokio::test]
async fn statusline_reports_stand_in_for_polls_clamp_stale_on_cover_end_and_sweep_8_day_files() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let account = sha256_prefix(UUID_A, 12);

    let old_report_path = report_path(&env, &account, Some("ancient-session"));
    fs::create_dir_all(old_report_path.parent().unwrap()).unwrap();
    fs::write(
        &old_report_path,
        json!({ "v": 2, "at": 1_000, "limits": { "weekly": { "percent": 5.0, "resetsAt": null } }, "mark": "r1" }).to_string(),
    )
    .unwrap();
    let nine_days_ago = SystemTime::now() - Duration::from_secs(9 * 86_400);
    fs::File::open(&old_report_path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(nine_days_ago))
        .unwrap();

    let poll_calls = Arc::new(AtomicUsize::new(0));
    let should_fail = Arc::new(Mutex::new(false));
    let calls_c = Arc::clone(&poll_calls);
    let fail_c = Arc::clone(&should_fail);

    let poller = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 100,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| {
            calls_c.fetch_add(1, Ordering::SeqCst);
            if *fail_c.lock().unwrap() {
                Err(UsageError {
                    code: "ENET",
                    message: "Connection to api.anthropic.com failed.".to_string(),
                    status: None,
                    retry_after_seconds: None,
                })
            } else {
                Ok(sample_quota(10.0, 40.0, now_ms()))
            }
        }),
    );

    poller.tick_once().await;
    assert_eq!(poll_calls.load(Ordering::SeqCst), 1);

    let t1 = now_ms();
    let reset = format_iso_ms(t1 + 3 * 86_400_000);
    let active_report_path = report_path(&env, &account, Some("live-session"));
    let rep_1 = Report {
        v: 2,
        at: t1,
        limits: ReportLimits {
            session: Some(ReportLimit {
                percent: 12.4,
                resets_at: Some(reset.clone()),
                fell: None,
            }),
            weekly: Some(ReportLimit {
                percent: 42.6,
                resets_at: Some(reset.clone()),
                fell: None,
            }),
        },
        mark: Some("r1:500".to_string()),
    };
    fs::write(&active_report_path, serde_json::to_vec(&rep_1).unwrap()).unwrap();

    poller.check_report(t1);
    assert!(
        !old_report_path.exists(),
        "8-day report sweep must remove ancient report"
    );

    let snap = poller.snapshot(t1);
    assert_eq!(snap.source.as_deref(), Some("statusline"));
    assert_eq!(snap.quota.limits[1].percent, Some(42.6));

    poller.tick_once().await;
    assert_eq!(
        poll_calls.load(Ordering::SeqCst),
        1,
        "fresh covering statusline report must suppress upstream poll"
    );

    let poller_err = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(|_| {
            Err(UsageError {
                code: "ENET",
                message: "Connection to api.anthropic.com failed.".to_string(),
                status: None,
                retry_after_seconds: None,
            })
        }),
    );
    let _ = fs::remove_file(&active_report_path);
    let _ = fs::remove_file(cache_dir(&env).join("last-request"));
    let _ = fs::remove_file(cache_dir(&env).join(format!("backoff-{account}.json")));
    poller_err.tick_once().await;
    assert!(poller_err.snapshot(now_ms()).stale);

    let mut rx = poller_err.subscribe();
    let t2 = now_ms();
    let rep_expiring = Report {
        v: 2,
        at: t2 - FRESH_MS + 120,
        limits: ReportLimits {
            session: None,
            weekly: Some(ReportLimit {
                percent: 55.0,
                resets_at: Some(reset),
                fell: None,
            }),
        },
        mark: Some("r2:900".to_string()),
    };
    let expiring_path = report_path(&env, &account, Some("expiring-session"));
    fs::write(&expiring_path, serde_json::to_vec(&rep_expiring).unwrap()).unwrap();

    poller_err.check_report(t2);
    let covered_snap = poller_err.snapshot(t2);
    assert!(!covered_snap.stale);
    assert_eq!(covered_snap.last_error, None);

    let expected_stale_since = format_iso_ms(rep_expiring.at + FRESH_MS);
    let expired_snap = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(PollerEvent::Update(s)) = rx.recv().await {
                if s.stale {
                    return s;
                }
            }
        }
    })
    .await
    .unwrap();

    assert!(expired_snap.stale);
    assert_eq!(expired_snap.stale_since, Some(expected_stale_since));
    assert_eq!(expired_snap.last_error.unwrap().code, "ENET");
}

#[tokio::test]
async fn follow_account_switches_history_between_ticks_and_mid_fetch() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let key_a = sha256_prefix(UUID_A, 12);
    let key_b = sha256_prefix(UUID_B, 12);
    let claude_json = env.home.join(".claude.json");

    let step = Arc::new(AtomicUsize::new(0));
    let step_c = Arc::clone(&step);
    let claude_json_c = claude_json.clone();

    let poller = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: 20,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| match step_c.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(sample_quota(30.0, 75.0, now_ms())),
            1 => Ok(sample_quota(5.0, 15.0, now_ms())),
            _ => {
                fs::write(
                    &claude_json_c,
                    json!({ "oauthAccount": { "accountUuid": UUID_A } }).to_string(),
                )
                .unwrap();
                Ok(sample_quota(31.0, 77.0, now_ms()))
            }
        }),
    );

    poller.tick_once().await;
    assert_eq!(poller.account(), key_a);
    assert_eq!(
        poller.snapshot(now_ms()).quota.limits[1].percent,
        Some(75.0)
    );

    fs::write(
        &claude_json,
        json!({ "oauthAccount": { "accountUuid": UUID_B } }).to_string(),
    )
    .unwrap();
    let _ = fs::remove_file(cache_dir(&env).join("last-request"));
    poller.tick_once().await;
    assert_eq!(poller.account(), key_b);
    assert_eq!(
        poller.snapshot(now_ms()).quota.limits[1].percent,
        Some(15.0),
        "switched account must not inherit previous account's held reading"
    );

    let _ = fs::remove_file(cache_dir(&env).join("last-request"));
    poller.tick_once().await;
    assert_eq!(poller.account(), key_a);
    assert_eq!(poller.history(now_ms()).samples.len(), 2);

    let b_lines = fs::read_to_string(cache_dir(&env).join(format!("history-{key_b}.jsonl")))
        .unwrap()
        .lines()
        .count();
    assert_eq!(b_lines, 1);
}

#[tokio::test]
async fn eauth_retries_once_and_non_eauth_errors_sanitize_public_message() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());

    let auth_attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&auth_attempts);
    let auth_poller = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| {
            if attempts_c.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(UsageError {
                    code: "EAUTH",
                    message: "Access token tok…(16 chars) was rejected.".to_string(),
                    status: Some(401),
                    retry_after_seconds: None,
                })
            } else {
                Ok(sample_quota(8.0, 22.0, now_ms()))
            }
        }),
    );

    auth_poller.tick_once().await;
    assert_eq!(auth_attempts.load(Ordering::SeqCst), 2);
    let ok_snap = auth_poller.snapshot(now_ms());
    assert!(!ok_snap.stale);
    assert!(ok_snap.has_data);
    assert_eq!(ok_snap.quota.limits[1].percent, Some(22.0));

    let _ = fs::remove_file(cache_dir(&env).join("last-request"));
    let nocreds_attempts = Arc::new(AtomicUsize::new(0));
    let nocreds_c = Arc::clone(&nocreds_attempts);
    let err_poller = QuotaPoller::new(
        PollerConfig {
            env,
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        mock_fetcher(move |_| {
            nocreds_c.fetch_add(1, Ordering::SeqCst);
            Err(UsageError {
                code: "ENOCREDS",
                message: "No credentials at /Users/secret-home/.claude/.credentials.json"
                    .to_string(),
                status: None,
                retry_after_seconds: None,
            })
        }),
    );
    let mut rx = err_poller.subscribe();
    err_poller.tick_once().await;
    assert_eq!(nocreds_attempts.load(Ordering::SeqCst), 1);

    let event = rx.try_recv().unwrap();
    match event {
        PollerEvent::Error {
            code,
            detail,
            snapshot,
        } => {
            assert_eq!(code, "ENOCREDS");
            assert!(detail.contains("/Users/secret-home/"));
            let pub_err = snapshot.last_error.unwrap();
            assert_eq!(pub_err.code, "ENOCREDS");
            assert_eq!(
                pub_err.message,
                "Credentials file is missing or unreadable."
            );
            assert!(!pub_err.message.contains("secret-home"));
        }
        PollerEvent::Update(_) => panic!("expected PollerEvent::Error"),
    }
}

#[tokio::test]
async fn http_quota_fetcher_with_url_fetches_and_normalizes_loopback_response() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let tmp = tempfile::tempdir().unwrap();
    let mut env = sandbox_env(tmp.path());
    let creds_path = tmp.path().join("creds.json");
    fs::write(
        &creds_path,
        json!({
            "claudeAiOauth": {
                "accessToken": "loopback-token-1234567890",
                "subscriptionType": "max",
                "rateLimitTier": "default_claude_max_20x"
            }
        })
        .to_string(),
    )
    .unwrap();
    env.ccquota_credentials_path = Some(creds_path);

    let reset = format_iso_ms(now_ms() + 86_400_000);
    let body = json!({
        "five_hour": { "utilization": 14.0, "resets_at": reset },
        "seven_day": { "utilization": 38.0, "resets_at": reset }
    })
    .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let fetcher = Arc::new(HttpQuotaFetcher::with_url(
        client,
        format!("http://{addr}/api/oauth/usage"),
    ));
    let poller = QuotaPoller::new(
        PollerConfig {
            env,
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        fetcher,
    );
    poller.tick_once().await;

    let snap = poller.snapshot(now_ms());
    assert!(snap.has_data);
    assert!(!snap.stale);
    assert_eq!(snap.source.as_deref(), Some("poll"));
    assert_eq!(snap.quota.limits[0].percent, Some(14.0));
    assert_eq!(snap.quota.limits[1].percent, Some(38.0));
    assert_eq!(snap.quota.plan.subscription_type.as_deref(), Some("max"));
}
