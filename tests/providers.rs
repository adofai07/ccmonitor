use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde_json::json;

use ccquota::cost::CostBridge;
use ccquota::fit::HISTORY_CAPACITY;
use ccquota::paths::{cache_dir, Env};
use ccquota::poller::{PollerConfig, QuotaFetcher, QuotaPoller};
use ccquota::providers::{parse_agy_json, AgyQuotaFetcher, CodexQuotaFetcher};
use ccquota::types::{format_iso_ms, Backend};
use ccquota::usage::{Quota, UsageError};

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

fn sandbox_env(root: &Path) -> Env {
    let home = root.join("home");
    let cache = root.join("cache");
    let codex_home = root.join("codex-home");
    let agy_dir = root.join("agy-data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&agy_dir).unwrap();
    Env {
        home,
        cwd: root.to_path_buf(),
        xdg_cache_home: Some(cache),
        codex_home: Some(codex_home),
        antigravity_app_data_dir: Some(agy_dir),
        ..Env::default()
    }
}

#[tokio::test]
async fn agy_fetcher_parses_live_schema_dormant_buckets_and_raw_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = sandbox_env(tmp.path());
    let now_ms = Utc::now().timestamp_millis();
    let gemini_reset = format_iso_ms(now_ms + 2 * 86_400_000);
    let claude_reset = format_iso_ms(now_ms + 3 * 86_400_000);
    let session_reset = format_iso_ms(now_ms + 3 * 3_600_000);

    let payload = json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            { "id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.9729, "reset_time": gemini_reset },
                            { "id": "gemini-5h", "window": "5h", "remaining_fraction": 0.9204, "reset_time": session_reset }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            { "id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.7062, "reset_time": claude_reset },
                            { "id": "3p-5h", "window": "5h", "remaining_fraction": 1 }
                        ]
                    }
                ]
            }
        }
    });

    let script = write_script(
        tmp.path(),
        "fake-agy",
        &format!("#!/bin/sh\ncat <<'EOF'\n{}\nEOF\n", payload),
    );
    env.agy_bin = Some(script);

    let fetcher = AgyQuotaFetcher::new();
    let (quota, src) = fetcher.fetch_with_source(&env).await.unwrap();
    assert_eq!(src, "poll");
    assert_eq!(quota.plan.subscription_type.as_deref(), Some("antigravity"));
    assert!(quota.raw.is_none());
    assert_eq!(quota.limits.len(), 3);

    assert_eq!(quota.limits[0].key, "session");
    assert_eq!(quota.limits[0].percent, Some(8.0));
    assert!(!quota.limits[0].dormant);

    assert_eq!(quota.limits[1].key, "weekly");
    assert_eq!(quota.limits[1].label, "Current week (Gemini)");
    assert_eq!(quota.limits[1].percent, Some(2.7));
    assert_eq!(
        quota.limits[1].resets_at.as_deref(),
        Some(gemini_reset.as_str())
    );

    assert_eq!(quota.limits[2].key, "claude_gpt");
    assert_eq!(quota.limits[2].label, "Current week (Claude & GPT)");
    assert_eq!(quota.limits[2].percent, Some(29.4));
    assert_eq!(
        quota.limits[2].resets_at.as_deref(),
        Some(claude_reset.as_str())
    );

    env.ccquota_raw = true;
    let raw_quota = fetcher.fetch(&env).await.unwrap();
    assert!(raw_quota.raw.is_some());

    // Dormant weekly bucket at 0% with absent reset_time.
    let dormant_json = json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [{ "id": "gemini-weekly", "window": "weekly", "remaining_fraction": 1 }]
                    }
                ]
            }
        }
    });
    let dq = parse_agy_json(&dormant_json, false, now_ms).unwrap();
    assert_eq!(dq.limits[1].percent, Some(0.0));
    assert!(dq.limits[1].dormant);
    assert!(!dq.limits[1].is_active);
    assert!(dq.limits[2].percent.is_none());
}

#[tokio::test]
async fn agy_fetcher_classifies_missing_binary_auth_rate_limit_and_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = sandbox_env(tmp.path());
    env.agy_bin = Some(tmp.path().join("does-not-exist-agy"));

    let fetcher = AgyQuotaFetcher::new().with_timeout(Duration::from_secs(5));
    let missing = fetcher.fetch(&env).await.unwrap_err();
    assert_eq!(missing.code, "ENOCREDS");

    env.agy_bin = Some(write_script(
        tmp.path(),
        "agy-auth",
        "#!/bin/sh\necho 'Error: unauthenticated, please sign in' >&2\nexit 1\n",
    ));
    assert_eq!(fetcher.fetch(&env).await.unwrap_err().code, "EAUTH");

    env.agy_bin = Some(write_script(
        tmp.path(),
        "agy-rate",
        "#!/bin/sh\necho 'HTTP 429 rate limit exceeded' >&2\nexit 1\n",
    ));
    assert_eq!(fetcher.fetch(&env).await.unwrap_err().code, "ERATE");

    env.agy_bin = Some(write_script(tmp.path(), "agy-slow", "#!/bin/sh\nsleep 5\n"));
    let short_fetcher = AgyQuotaFetcher::new().with_timeout(Duration::from_millis(250));
    assert_eq!(short_fetcher.fetch(&env).await.unwrap_err().code, "ENET");
}

#[tokio::test]
async fn codex_rpc_skips_unsolicited_notifications_and_reads_rate_limits_by_id() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = sandbox_env(tmp.path());
    let now_sec = Utc::now().timestamp();
    let primary_reset = now_sec + 7_200;
    let secondary_reset = now_sec + 4 * 86_400;

    let script = write_script(
        tmp.path(),
        "fake-codex",
        &format!(
            r#"#!/bin/sh
if [ "$1" != "app-server" ] || [ "$2" != "--stdio" ]; then
  echo "bad args: $*" >&2
  exit 2
fi
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","method":"remoteControl/status/changed","params":{{"connected":false}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"serverInfo":{{"name":"codex"}}}}}}'
      ;;
    *'"method":"account/rateLimits/read"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","method":"telemetry/heartbeat","params":{{}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"accountId":"acct-123","rateLimits":{{"planType":"plus","primary":null,"secondary":null}},"rateLimitsByLimitId":{{"codex":{{"planType":"pro","primary":{{"usedPercent":19,"resetsAt":{primary_reset},"windowDurationMins":300}},"secondary":{{"usedPercent":63,"resetsAt":{secondary_reset},"windowDurationMins":10080}}}}}}}}}}'
      ;;
  esac
done
"#
        ),
    );
    env.codex_bin = Some(script);

    let fetcher = CodexQuotaFetcher::new();
    let (quota, src) = fetcher.fetch_with_source(&env).await.unwrap();
    assert_eq!(src, "poll");
    assert_eq!(quota.plan.subscription_type.as_deref(), Some("pro"));
    assert_eq!(quota.limits[0].key, "session");
    assert_eq!(quota.limits[0].label, "Current session (Codex)");
    assert_eq!(quota.limits[0].percent, Some(19.0));
    assert_eq!(quota.limits[0].window_seconds, 18_000);

    assert_eq!(quota.limits[1].key, "weekly");
    assert_eq!(quota.limits[1].label, "Current week (Codex)");
    assert_eq!(quota.limits[1].percent, Some(63.0));
    assert_eq!(quota.limits[1].window_seconds, 604_800);
    assert_eq!(
        quota.limits[1].resets_at.as_deref(),
        Some(format_iso_ms(secondary_reset * 1_000).as_str())
    );
}

#[tokio::test]
async fn codex_rpc_falls_back_to_newest_non_expired_rollout_jsonl_on_auth_error() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = sandbox_env(tmp.path());
    let codex_unauth = write_script(
        tmp.path(),
        "codex-unauth",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
      ;;
    *'"method":"account/rateLimits/read"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32600,"message":"codex account authentication required to read rate limits"}}'
      ;;
  esac
done
"#,
    );
    env.codex_bin = Some(codex_unauth);

    let fetcher = CodexQuotaFetcher::new();
    // Without rollouts, surfaces the RPC EAUTH error.
    assert_eq!(
        fetcher.fetch_with_source(&env).await.unwrap_err().code,
        "EAUTH"
    );

    let sessions = env.codex_home.as_ref().unwrap().join("sessions/2026/12");
    fs::create_dir_all(&sessions).unwrap();
    let now_sec = Utc::now().timestamp();
    let expired_sec = now_sec - 600;
    let valid_weekly_sec = now_sec + 3 * 86_400;

    let older_ts = format_iso_ms((now_sec - 300) * 1_000);
    let newer_ts = format_iso_ms((now_sec - 30) * 1_000);

    // Older rollout has active weekly = 20%.
    fs::write(
        sessions.join("rollout-2026-12-29-old.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "event_msg",
                "timestamp": older_ts,
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "plan_type": "plus",
                        "primary": { "used_percent": 10, "resets_at": valid_weekly_sec },
                        "secondary": { "used_percent": 20, "resets_at": valid_weekly_sec }
                    }
                }
            })
        ),
    )
    .unwrap();

    // Newer rollout has expired 5h primary and valid 7d secondary = 47%.
    fs::write(
        sessions.join("rollout-2026-12-29-new.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "event_msg",
                "timestamp": newer_ts,
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "plan_type": "team",
                        "primary": { "used_percent": 99, "resets_at": expired_sec },
                        "secondary": { "used_percent": 47, "resets_at": valid_weekly_sec }
                    }
                }
            })
        ),
    )
    .unwrap();

    let (quota, src) = fetcher.fetch_with_source(&env).await.unwrap();
    assert_eq!(src, "rollout");
    assert_eq!(quota.plan.subscription_type.as_deref(), Some("team"));
    assert_eq!(quota.limits[0].percent, None);
    assert_eq!(quota.limits[1].percent, Some(47.0));

    // When all rollout windows are expired, fallback yields None and returns EAUTH.
    fs::remove_file(sessions.join("rollout-2026-12-29-old.jsonl")).unwrap();
    fs::write(
        sessions.join("rollout-2026-12-29-new.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "event_msg",
                "timestamp": newer_ts,
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "primary": { "used_percent": 50, "resets_at": expired_sec },
                        "secondary": { "used_percent": 80, "resets_at": expired_sec }
                    }
                }
            })
        ),
    )
    .unwrap();
    assert_eq!(
        fetcher.fetch_with_source(&env).await.unwrap_err().code,
        "EAUTH"
    );
}

struct SequenceAgyFetcher {
    step: AtomicUsize,
    reset: String,
}

#[async_trait::async_trait]
impl QuotaFetcher for SequenceAgyFetcher {
    async fn fetch(&self, _env: &Env) -> Result<Quota, UsageError> {
        let i = self.step.fetch_add(1, Ordering::SeqCst) as f64;
        let now_ms = Utc::now().timestamp_millis();
        let rem_g = (1.0 - (10.0 + i * 2.0) / 100.0).clamp(0.0, 1.0);
        let rem_3p = (1.0 - (20.0 + i * 5.0) / 100.0).clamp(0.0, 1.0);
        let raw = json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                { "id": "gemini-weekly", "window": "weekly", "remaining_fraction": rem_g, "reset_time": self.reset }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                { "id": "3p-weekly", "window": "weekly", "remaining_fraction": rem_3p, "reset_time": self.reset }
                            ]
                        }
                    ]
                }
            }
        });
        parse_agy_json(&raw, false, now_ms)
    }

    fn account_key(&self, _env: &Env) -> String {
        "agyacct000001".to_string()
    }
}

#[tokio::test]
async fn poller_isolates_agy_cache_files_and_fits_claude_gpt_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let now_ms = Utc::now().timestamp_millis();
    let reset = format_iso_ms(now_ms + 4 * 86_400_000);

    let fetcher = Arc::new(SequenceAgyFetcher {
        step: AtomicUsize::new(0),
        reset,
    });
    let poller = QuotaPoller::new_for_backend(
        PollerConfig {
            env: env.clone(),
            interval_ms: 20,
            capacity: HISTORY_CAPACITY,
        },
        Backend::Agy,
        fetcher,
    );

    for _ in 0..4 {
        poller.tick_once().await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let dir = cache_dir(&env);
    assert!(dir.join("history-agy-agyacct000001.jsonl").is_file());
    assert!(dir.join("last-request-agy").is_file());
    assert!(!dir.join("last-request").exists());

    let snap = poller.snapshot(Utc::now().timestamp_millis());
    assert_eq!(snap.backend, Backend::Agy);
    assert_eq!(snap.quota.limits[2].key, "claude_gpt");
    assert_eq!(snap.quota.limits[2].percent, Some(35.0));

    let hist = poller.history(Utc::now().timestamp_millis());
    assert_eq!(hist.samples.len(), 4);
    assert_eq!(hist.limits[2].key, "claude_gpt");
    assert!(
        hist.limits[2]
            .burn_percent_per_hour
            .is_some_and(|r| r > 0.0),
        "expected positive burn rate for claude_gpt slot, got {:?}",
        hist.limits[2]
    );
}

#[tokio::test]
async fn cost_bridge_handles_codex_schema_and_returns_unsupported_for_agy() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_ccusage = write_script(
        tmp.path(),
        "fake-ccusage",
        r#"#!/bin/sh
if [ "$1" = "codex" ]; then
  printf '%s\n' '{"daily":[{"date":"2099-01-01","costUSD":4.0,"models":{"gpt-5":{"totalTokens":750},"o3":{"totalTokens":250}}}]}'
else
  printf '%s\n' '{"daily":[]}'
fi
"#,
    );

    let codex_bridge = CostBridge::for_backend(&fake_ccusage, Backend::Codex);
    let codex_cost = codex_bridge.get_cost().await;
    assert!(!codex_cost.stale);
    assert!(codex_cost.error.is_none());
    assert_eq!(codex_cost.seven_day_total, 4.0);
    assert_eq!(codex_cost.models.len(), 2);
    assert_eq!(codex_cost.models[0].name, "gpt-5");
    assert_eq!(codex_cost.models[0].cost, 3.0);
    assert_eq!(codex_cost.models[1].name, "o3");
    assert_eq!(codex_cost.models[1].cost, 1.0);

    let agy_bridge = CostBridge::for_backend("/nonexistent-ccusage", Backend::Agy);
    let agy_cost = agy_bridge.get_cost().await;
    assert!(!agy_cost.stale);
    assert_eq!(agy_cost.seven_day_total, 0.0);
    assert!(agy_cost.models.is_empty());
    assert_eq!(
        agy_cost.error.as_ref().map(|e| e.code.as_str()),
        Some("EUNSUPPORTED")
    );
}
