use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use chrono::Utc;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

use crate::paths::{antigravity_dir, codex_dir, resolve_binary, settled_path, sha256_prefix, Env};
use crate::poller::QuotaFetcher;
use crate::types::{format_iso_ms, parse_iso_ms, Backend};
use crate::usage::{
    compute_state_for_window, empty_quota, resolve_thresholds, seconds_until, ExtraUsage,
    LimitReading, LimitState, PlanInfo, Quota, UsageError, SESSION_WINDOW_SECONDS,
    WEEKLY_WINDOW_SECONDS,
};

const DEFAULT_CLI_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CLI_STDOUT: usize = 4 * 1024 * 1024;
const ROLLOUT_MAX_FILES: usize = 10;
const ROLLOUT_TAIL_BYTES: u64 = 256 * 1024;
const WEEKLY_WINDOW_MIN_MINS: u64 = 1_440;

pub fn slot_keys_for_backend(backend: Backend) -> [&'static str; 3] {
    match backend {
        Backend::Claude => ["session", "weekly", "fable"],
        Backend::Agy => ["session", "weekly", "claude_gpt"],
        Backend::Codex => ["session", "weekly", "fable"],
    }
}

pub fn empty_quota_for_backend(backend: Backend, include_raw: bool, now_ms: i64) -> Quota {
    match backend {
        Backend::Claude => empty_quota(include_raw, now_ms),
        Backend::Agy => Quota {
            fetched_at: format_iso_ms(now_ms),
            plan: PlanInfo {
                subscription_type: Some("antigravity".to_string()),
                rate_limit_tier: None,
            },
            limits: vec![
                unknown_limit(
                    "session",
                    "Current session (Gemini)",
                    SESSION_WINDOW_SECONDS,
                ),
                unknown_limit("weekly", "Current week (Gemini)", WEEKLY_WINDOW_SECONDS),
                unknown_limit(
                    "claude_gpt",
                    "Current week (Claude & GPT)",
                    WEEKLY_WINDOW_SECONDS,
                ),
            ],
            thresholds: resolve_thresholds(None),
            extra_usage: ExtraUsage {
                enabled: false,
                disabled_reason: None,
            },
            raw: include_raw.then_some(Value::Null),
        },
        Backend::Codex => Quota {
            fetched_at: format_iso_ms(now_ms),
            plan: PlanInfo {
                subscription_type: None,
                rate_limit_tier: None,
            },
            limits: vec![
                unknown_limit("session", "Current session (Codex)", SESSION_WINDOW_SECONDS),
                unknown_limit("weekly", "Current week (Codex)", WEEKLY_WINDOW_SECONDS),
                unknown_limit("fable", "Current week (scoped)", WEEKLY_WINDOW_SECONDS),
            ],
            thresholds: resolve_thresholds(None),
            extra_usage: ExtraUsage {
                enabled: false,
                disabled_reason: None,
            },
            raw: include_raw.then_some(Value::Null),
        },
    }
}

pub fn agy_account_key(env: &Env) -> String {
    let dir = antigravity_dir(env);
    if let Some(id) = read_trimmed_file(&dir.join("installation_id")) {
        return sha256_prefix(&id, 12);
    }
    if let Some(ref custom) = env.antigravity_app_data_dir {
        if !custom.as_os_str().is_empty() {
            let settled = settled_path(custom);
            return sha256_prefix(&settled.to_string_lossy(), 12);
        }
    }
    "default".to_string()
}

pub fn codex_account_key(env: &Env) -> String {
    let dir = codex_dir(env);
    if let Ok(bytes) = fs::read(dir.join("auth.json")) {
        if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
            let acct = val
                .get("tokens")
                .and_then(|t| t.get("account_id"))
                .and_then(Value::as_str)
                .or_else(|| val.get("account_id").and_then(Value::as_str))
                .or_else(|| val.get("accountId").and_then(Value::as_str));
            if let Some(id) = acct.filter(|s| !s.trim().is_empty()) {
                return sha256_prefix(id.trim(), 12);
            }
        }
    }
    if let Some(id) = read_trimmed_file(&dir.join("installation_id")) {
        return sha256_prefix(&id, 12);
    }
    if let Some(ref custom) = env.codex_home {
        if !custom.as_os_str().is_empty() {
            let settled = settled_path(custom);
            return sha256_prefix(&settled.to_string_lossy(), 12);
        }
    }
    "default".to_string()
}

#[derive(Clone, Debug)]
pub struct AgyQuotaFetcher {
    timeout: Duration,
}

impl Default for AgyQuotaFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyQuotaFetcher {
    pub fn new() -> Self {
        Self {
            timeout: DEFAULT_CLI_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait::async_trait]
impl QuotaFetcher for AgyQuotaFetcher {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError> {
        fetch_agy_quota(env, self.timeout).await
    }

    fn account_key(&self, env: &Env) -> String {
        agy_account_key(env)
    }
}

#[derive(Clone, Debug)]
pub struct CodexQuotaFetcher {
    timeout: Duration,
}

impl Default for CodexQuotaFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexQuotaFetcher {
    pub fn new() -> Self {
        Self {
            timeout: DEFAULT_CLI_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait::async_trait]
impl QuotaFetcher for CodexQuotaFetcher {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError> {
        let (quota, _) = self.fetch_with_source(env).await?;
        Ok(quota)
    }

    async fn fetch_with_source(&self, env: &Env) -> Result<(Quota, &'static str), UsageError> {
        match fetch_codex_rpc(env, self.timeout).await {
            Ok(quota) => Ok((quota, "poll")),
            Err(rpc_err) => {
                let now_ms = Utc::now().timestamp_millis();
                if let Some(quota) = read_codex_rollout_quota(env, now_ms) {
                    Ok((quota, "rollout"))
                } else {
                    Err(rpc_err)
                }
            }
        }
    }

    fn account_key(&self, env: &Env) -> String {
        codex_account_key(env)
    }
}

pub async fn fetch_agy_quota(env: &Env, timeout: Duration) -> Result<Quota, UsageError> {
    let bin = resolve_binary(env, env.agy_bin.as_deref(), "agy");
    let mut cmd = Command::new(&bin);
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(ref dir) = env.antigravity_app_data_dir {
        if !dir.as_os_str().is_empty() {
            cmd.env("ANTIGRAVITY_APP_DATA_DIR", dir);
        }
    }
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            usage_err(
                "ENOCREDS",
                "Antigravity CLI (agy) is not installed or not on PATH.",
            )
        } else {
            usage_err("EAPI", format!("failed to launch agy: {err}"))
        }
    })?;

    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let mut stdout_task = tokio::spawn(read_capped(stdout, MAX_CLI_STDOUT));
    let mut stderr_task = tokio::spawn(read_capped(stderr, 64 * 1024));

    let wait_res = tokio::time::timeout(timeout, async {
        let out = (&mut stdout_task).await;
        let err = (&mut stderr_task).await;
        let status = child.wait().await;
        (out, err, status)
    })
    .await;

    let (out_bytes, err_bytes, status) = match wait_res {
        Ok((Ok(Ok(out)), Ok(Ok(err)), Ok(status))) => (out, err, status),
        Ok((_, _, Err(e))) => {
            terminate_process_group(&mut child, pid).await;
            return Err(usage_err("EAPI", format!("agy process wait failed: {e}")));
        }
        Ok(_) => {
            terminate_process_group(&mut child, pid).await;
            return Err(usage_err("EAPI", "failed reading agy output."));
        }
        Err(_) => {
            terminate_process_group(&mut child, pid).await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(usage_err(
                "ENET",
                format!("agy usage timed out after {}ms.", timeout.as_millis()),
            ));
        }
    };

    let stdout_str = String::from_utf8_lossy(&out_bytes);
    let stderr_str = String::from_utf8_lossy(&err_bytes);

    if !status.success() {
        let combined = format!("{stderr_str}\n{stdout_str}");
        let code = classify_cli_error(&combined);
        let detail = first_non_empty_line(&stderr_str)
            .or_else(|| first_non_empty_line(&stdout_str))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("agy usage exited with {status}"));
        return Err(usage_err(code, detail));
    }

    let json: Value = serde_json::from_slice(&out_bytes)
        .map_err(|_| usage_err("EAPI", "agy usage printed output that is not valid JSON."))?;

    let now_ms = Utc::now().timestamp_millis();
    parse_agy_json(&json, env.ccquota_raw, now_ms)
}

pub fn parse_agy_json(json: &Value, include_raw: bool, now_ms: i64) -> Result<Quota, UsageError> {
    if let Some(status) = json.get("status").and_then(Value::as_str) {
        if !status.eq_ignore_ascii_case("SUCCESS") && !status.eq_ignore_ascii_case("OK") {
            let msg = json
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .or_else(|| json.get("message").and_then(Value::as_str))
                .unwrap_or("agy usage reported an error");
            return Err(usage_err(classify_cli_error(msg), msg));
        }
    }

    let groups = json
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)
        .or_else(|| {
            json.get("data")
                .and_then(|d| d.get("groups"))
                .and_then(Value::as_array)
        })
        .or_else(|| json.get("groups").and_then(Value::as_array))
        .ok_or_else(|| usage_err("EAPI", "agy usage returned a body with no quota groups."))?;

    let mut gemini_5h: Option<&Value> = None;
    let mut gemini_weekly: Option<&Value> = None;
    let mut third_party_weekly: Option<&Value> = None;
    let mut fallback_weekly: Vec<&Value> = Vec::new();
    let mut fallback_5h: Vec<&Value> = Vec::new();

    for group in groups {
        let group_name = group
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let id = bucket
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let window = bucket
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();

            let is_weekly =
                window == "weekly" || window == "7d" || id.contains("weekly") || id.contains("7d");
            let is_5h = window == "5h"
                || window == "session"
                || id.contains("5h")
                || id.contains("session");

            let is_gemini = group_name.contains("gemini") || id.starts_with("gemini");
            let is_3p = group_name.contains("claude")
                || group_name.contains("gpt")
                || group_name.contains("3p")
                || id.starts_with("3p")
                || id.contains("claude");

            if is_gemini && is_5h && gemini_5h.is_none() {
                gemini_5h = Some(bucket);
            } else if is_gemini && is_weekly && gemini_weekly.is_none() {
                gemini_weekly = Some(bucket);
            } else if is_3p && is_weekly && third_party_weekly.is_none() {
                third_party_weekly = Some(bucket);
            }

            if is_weekly {
                fallback_weekly.push(bucket);
            } else if is_5h {
                fallback_5h.push(bucket);
            }
        }
    }

    if gemini_5h.is_none() {
        gemini_5h = fallback_5h.first().copied();
    }
    if gemini_weekly.is_none() {
        gemini_weekly = fallback_weekly.first().copied();
    }
    if third_party_weekly.is_none() {
        third_party_weekly = fallback_weekly
            .iter()
            .copied()
            .find(|&b| gemini_weekly.is_none_or(|g| !std::ptr::eq(b, g)));
    }

    let limits = vec![
        build_agy_limit(
            "session",
            "Current session (Gemini)",
            SESSION_WINDOW_SECONDS,
            gemini_5h,
            now_ms,
        ),
        build_agy_limit(
            "weekly",
            "Current week (Gemini)",
            WEEKLY_WINDOW_SECONDS,
            gemini_weekly,
            now_ms,
        ),
        build_agy_limit(
            "claude_gpt",
            "Current week (Claude & GPT)",
            WEEKLY_WINDOW_SECONDS,
            third_party_weekly,
            now_ms,
        ),
    ];

    if limits.iter().all(|l| l.percent.is_none()) {
        return Err(usage_err(
            "EAPI",
            "agy usage returned no recognizable quota buckets.",
        ));
    }

    Ok(Quota {
        fetched_at: format_iso_ms(now_ms),
        plan: PlanInfo {
            subscription_type: Some("antigravity".to_string()),
            rate_limit_tier: None,
        },
        limits,
        thresholds: resolve_thresholds(None),
        extra_usage: ExtraUsage {
            enabled: false,
            disabled_reason: None,
        },
        raw: include_raw.then(|| json.clone()),
    })
}

fn build_agy_limit(
    key: &str,
    label: &str,
    window_seconds: u64,
    bucket: Option<&Value>,
    now_ms: i64,
) -> LimitReading {
    let Some(bucket) = bucket else {
        return unknown_limit(key, label, window_seconds);
    };

    let percent = bucket
        .get("remaining_fraction")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|rem| round_tenths(((1.0 - rem) * 100.0).clamp(0.0, 100.0)))
        .or_else(|| {
            bucket
                .get("used_fraction")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .map(|used| round_tenths((used * 100.0).clamp(0.0, 100.0)))
        })
        .or_else(|| {
            bucket
                .get("used_percent")
                .or_else(|| bucket.get("utilization"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .map(|pct| round_tenths(pct.clamp(0.0, 100.0)))
        });

    let resets_at = bucket
        .get("reset_time")
        .or_else(|| bucket.get("resets_at"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);

    let is_active = percent.is_some() && resets_at.is_some();
    let dormant = percent.is_some() && resets_at.is_none();
    let state = compute_state_for_window(
        key,
        window_seconds,
        percent,
        resets_at.as_deref(),
        None,
        now_ms,
    );

    LimitReading {
        key: key.to_string(),
        label: label.to_string(),
        percent,
        state,
        dormant,
        is_active,
        resets_in_seconds: seconds_until(resets_at.as_deref(), now_ms),
        resets_at,
        window_seconds,
    }
}

pub async fn fetch_codex_rpc(env: &Env, timeout: Duration) -> Result<Quota, UsageError> {
    let bin = resolve_binary(env, env.codex_bin.as_deref(), "codex");
    let mut cmd = Command::new(&bin);
    cmd.args(["app-server", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(ref home) = env.codex_home {
        if !home.as_os_str().is_empty() {
            cmd.env("CODEX_HOME", home);
        }
    }
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            usage_err(
                "ENOCREDS",
                "Codex CLI (codex) is not installed or not on PATH.",
            )
        } else {
            usage_err("EAPI", format!("failed to launch codex app-server: {err}"))
        }
    })?;

    let pid = child.id();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut stderr_task = tokio::spawn(read_capped(stderr, 32 * 1024));

    let rpc_result = tokio::time::timeout(timeout, async {
        let mut lines = BufReader::new(stdout).lines();

        let init_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "ccquota",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": {
                    "experimentalApi": true,
                },
            }
        });
        write_json_line(&mut stdin, &init_req).await?;
        let init_resp = read_rpc_response(&mut lines, 1).await?;
        if let Some(err_obj) = init_resp.get("error") {
            return Err(rpc_error_to_usage_error(err_obj));
        }

        let initialized_notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        });
        write_json_line(&mut stdin, &initialized_notif).await?;

        let read_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "account/rateLimits/read",
            "params": {}
        });
        write_json_line(&mut stdin, &read_req).await?;
        let read_resp = read_rpc_response(&mut lines, 2).await?;
        if let Some(err_obj) = read_resp.get("error") {
            return Err(rpc_error_to_usage_error(err_obj));
        }

        let result = read_resp
            .get("result")
            .ok_or_else(|| usage_err("EAPI", "codex app-server response had no result field."))?;

        let now_ms = Utc::now().timestamp_millis();
        parse_codex_rpc_result(result, env.ccquota_raw, now_ms)
    })
    .await;

    drop(stdin);
    terminate_process_group(&mut child, pid).await;

    let stderr_tail = match tokio::time::timeout(Duration::from_millis(100), &mut stderr_task).await
    {
        Ok(Ok(Ok(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
        _ => {
            stderr_task.abort();
            String::new()
        }
    };

    match rpc_result {
        Ok(Ok(quota)) => Ok(quota),
        Ok(Err(mut err)) => {
            if err.code == "EAPI" && !stderr_tail.trim().is_empty() {
                let classified = classify_cli_error(&stderr_tail);
                if classified != "EAPI" {
                    err.code = classified;
                }
            }
            Err(err)
        }
        Err(_) => Err(usage_err(
            "ENET",
            format!(
                "codex app-server timed out after {}ms.",
                timeout.as_millis()
            ),
        )),
    }
}

pub fn parse_codex_rpc_result(
    result: &Value,
    include_raw: bool,
    now_ms: i64,
) -> Result<Quota, UsageError> {
    let by_id = result
        .get("rateLimitsByLimitId")
        .or_else(|| result.get("rate_limits_by_limit_id"))
        .and_then(Value::as_object);

    let snapshot = by_id
        .and_then(|map| map.get("codex"))
        .filter(|v| snapshot_has_window(v))
        .or_else(|| {
            result
                .get("rateLimits")
                .or_else(|| result.get("rate_limits"))
                .filter(|v| snapshot_has_window(v))
        })
        .or_else(|| by_id.and_then(|map| map.values().find(|v| snapshot_has_window(v))))
        .or_else(|| {
            result
                .get("rateLimits")
                .or_else(|| result.get("rate_limits"))
        })
        .ok_or_else(|| usage_err("EAPI", "codex app-server returned no rateLimits snapshot."))?;

    let plan_type = snapshot
        .get("planType")
        .or_else(|| snapshot.get("plan_type"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);

    let mut primary = snapshot
        .get("primary")
        .and_then(|v| parse_codex_window(v, SESSION_WINDOW_SECONDS));
    let mut secondary = snapshot
        .get("secondary")
        .and_then(|v| parse_codex_window(v, WEEKLY_WINDOW_SECONDS));

    // If a plan only exposes a weekly window in `primary`, promote it to the `weekly` slot.
    if secondary.is_none() {
        if let Some(ref p) = primary {
            if p.window_seconds >= WEEKLY_WINDOW_MIN_MINS * 60 {
                secondary = primary.take();
            }
        }
    }

    if primary.is_none() && secondary.is_none() {
        return Err(usage_err(
            "EAPI",
            "codex app-server returned empty rate limit windows.",
        ));
    }

    Ok(build_codex_quota(
        primary.as_ref(),
        secondary.as_ref(),
        plan_type,
        include_raw.then(|| result.clone()),
        now_ms,
    ))
}

pub fn read_codex_rollout_quota(env: &Env, now_ms: i64) -> Option<Quota> {
    let sessions_dir = codex_dir(env).join("sessions");
    if !sessions_dir.is_dir() {
        return None;
    }

    let mut files = Vec::new();
    collect_rollout_files(&sessions_dir, &mut files);
    if files.is_empty() {
        return None;
    }

    files.sort_by(|a, b| b.1.cmp(&a.1));

    struct Candidate {
        event_ms: i64,
        primary: Option<CodexWindow>,
        secondary: Option<CodexWindow>,
        plan_type: Option<String>,
        raw: Value,
    }

    let mut best: Option<Candidate> = None;

    for (path, mtime_ms) in files.into_iter().take(ROLLOUT_MAX_FILES) {
        let Ok(lines) = read_tail_lines(&path, ROLLOUT_TAIL_BYTES) else {
            continue;
        };
        for line in lines.into_iter().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.contains("rate_limits") {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if val.get("type").and_then(Value::as_str) != Some("event_msg") {
                continue;
            }
            let Some(payload) = val.get("payload").and_then(Value::as_object) else {
                continue;
            };
            if payload.get("type").and_then(Value::as_str) != Some("token_count") {
                continue;
            }
            let Some(rate_limits) = payload.get("rate_limits").filter(|v| v.is_object()) else {
                continue;
            };

            let event_ms = val
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
                .unwrap_or(mtime_ms);

            let plan_type = rate_limits
                .get("plan_type")
                .or_else(|| rate_limits.get("planType"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned);

            let mut primary = find_window(rate_limits, &["primary", "five_hour", "5h"])
                .and_then(|v| parse_codex_window(v, SESSION_WINDOW_SECONDS))
                .filter(|w| !is_window_expired(w, now_ms));
            let mut secondary =
                find_window(rate_limits, &["secondary", "seven_day", "weekly", "7d"])
                    .and_then(|v| parse_codex_window(v, WEEKLY_WINDOW_SECONDS))
                    .filter(|w| !is_window_expired(w, now_ms));

            if secondary.is_none() {
                if let Some(ref p) = primary {
                    if p.window_seconds >= WEEKLY_WINDOW_MIN_MINS * 60 {
                        secondary = primary.take();
                    }
                }
            }

            if primary.is_none() && secondary.is_none() {
                continue;
            }

            let replace = best.as_ref().is_none_or(|cur| event_ms > cur.event_ms);
            if replace {
                best = Some(Candidate {
                    event_ms,
                    primary,
                    secondary,
                    plan_type,
                    raw: rate_limits.clone(),
                });
            }
            break;
        }
    }

    let best = best?;
    let mut quota = build_codex_quota(
        best.primary.as_ref(),
        best.secondary.as_ref(),
        best.plan_type,
        env.ccquota_raw.then_some(best.raw),
        now_ms,
    );
    quota.fetched_at = format_iso_ms(best.event_ms);
    Some(quota)
}

#[derive(Clone, Debug)]
struct CodexWindow {
    percent: f64,
    resets_at: Option<String>,
    window_seconds: u64,
}

fn snapshot_has_window(val: &Value) -> bool {
    val.get("primary").is_some_and(|w| !w.is_null())
        || val.get("secondary").is_some_and(|w| !w.is_null())
}

fn find_window<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| obj.get(*k).filter(|v| v.is_object()))
}

fn parse_codex_window(val: &Value, default_window_seconds: u64) -> Option<CodexWindow> {
    let percent = val
        .get("usedPercent")
        .or_else(|| val.get("used_percent"))
        .or_else(|| val.get("used_percentage"))
        .or_else(|| val.get("utilization"))
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())?
        .clamp(0.0, 100.0);

    let resets_at = val
        .get("resetsAt")
        .or_else(|| val.get("resets_at"))
        .or_else(|| val.get("reset_at"))
        .and_then(parse_codex_reset);

    let window_seconds = val
        .get("windowDurationMins")
        .or_else(|| val.get("window_minutes"))
        .or_else(|| val.get("window_duration_mins"))
        .and_then(Value::as_u64)
        .filter(|&m| m > 0)
        .map(|m| m.saturating_mul(60))
        .unwrap_or(default_window_seconds);

    Some(CodexWindow {
        percent: round_tenths(percent),
        resets_at,
        window_seconds,
    })
}

fn parse_codex_reset(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let ms = parse_iso_ms(s)?;
        return Some(format_iso_ms(ms));
    }
    let num = val.as_f64().filter(|n| n.is_finite() && *n > 0.0)?;
    if (1e9..=1e11).contains(&num) {
        Some(format_iso_ms((num * 1_000.0).round() as i64))
    } else if (1e11..=1e14).contains(&num) {
        Some(format_iso_ms(num.round() as i64))
    } else {
        None
    }
}

fn is_window_expired(window: &CodexWindow, now_ms: i64) -> bool {
    window
        .resets_at
        .as_deref()
        .and_then(parse_iso_ms)
        .is_some_and(|reset_ms| reset_ms <= now_ms)
}

fn build_codex_quota(
    primary: Option<&CodexWindow>,
    secondary: Option<&CodexWindow>,
    plan_type: Option<String>,
    raw: Option<Value>,
    now_ms: i64,
) -> Quota {
    let session_limit = match primary {
        Some(w) => limit_from_window("session", "Current session (Codex)", w, now_ms),
        None => unknown_limit("session", "Current session (Codex)", SESSION_WINDOW_SECONDS),
    };
    let weekly_limit = match secondary {
        Some(w) => limit_from_window("weekly", "Current week (Codex)", w, now_ms),
        None => unknown_limit("weekly", "Current week (Codex)", WEEKLY_WINDOW_SECONDS),
    };
    let scoped_limit = unknown_limit("fable", "Current week (scoped)", WEEKLY_WINDOW_SECONDS);

    Quota {
        fetched_at: format_iso_ms(now_ms),
        plan: PlanInfo {
            subscription_type: plan_type.or_else(|| Some("codex".to_string())),
            rate_limit_tier: None,
        },
        limits: vec![session_limit, weekly_limit, scoped_limit],
        thresholds: resolve_thresholds(None),
        extra_usage: ExtraUsage {
            enabled: false,
            disabled_reason: None,
        },
        raw,
    }
}

fn limit_from_window(key: &str, label: &str, window: &CodexWindow, now_ms: i64) -> LimitReading {
    let is_active = window.resets_at.is_some();
    let dormant = window.resets_at.is_none();
    let state = compute_state_for_window(
        key,
        window.window_seconds,
        Some(window.percent),
        window.resets_at.as_deref(),
        None,
        now_ms,
    );
    LimitReading {
        key: key.to_string(),
        label: label.to_string(),
        percent: Some(window.percent),
        state,
        dormant,
        is_active,
        resets_in_seconds: seconds_until(window.resets_at.as_deref(), now_ms),
        resets_at: window.resets_at.clone(),
        window_seconds: window.window_seconds,
    }
}

fn unknown_limit(key: &str, label: &str, window_seconds: u64) -> LimitReading {
    LimitReading {
        key: key.to_string(),
        label: label.to_string(),
        percent: None,
        state: LimitState::Unknown,
        dormant: false,
        is_active: false,
        resets_at: None,
        resets_in_seconds: None,
        window_seconds,
    }
}

async fn write_json_line<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    val: &Value,
) -> Result<(), UsageError> {
    let mut line = serde_json::to_string(val)
        .map_err(|e| usage_err("EAPI", format!("failed to serialize RPC request: {e}")))?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|e| usage_err("EAPI", format!("failed to write to codex app-server: {e}")))?;
    writer.flush().await.map_err(|e| {
        usage_err(
            "EAPI",
            format!("failed to flush codex app-server stdin: {e}"),
        )
    })
}

async fn read_rpc_response<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
    want_id: i64,
) -> Result<Value, UsageError> {
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if val.get("id").and_then(Value::as_i64) == Some(want_id) {
                    return Ok(val);
                }
            }
            Ok(None) => {
                return Err(usage_err(
                    "EAPI",
                    "codex app-server closed stdout before responding.",
                ));
            }
            Err(e) => {
                return Err(usage_err(
                    "EAPI",
                    format!("failed reading codex app-server stdout: {e}"),
                ));
            }
        }
    }
}

fn rpc_error_to_usage_error(err_obj: &Value) -> UsageError {
    let message = err_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("codex app-server returned an error");
    usage_err(classify_cli_error(message), message)
}

fn classify_cli_error(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if lower.contains("not logged in")
        || lower.contains("authentication required")
        || lower.contains("unauthenticated")
        || lower.contains("unauthorized")
        || lower.contains("sign in")
        || lower.contains("login required")
        || lower.contains("codex login")
        || lower.contains("401")
    {
        "EAUTH"
    } else if lower.contains("rate limit")
        || lower.contains("429")
        || lower.contains("too many requests")
    {
        "ERATE"
    } else if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("network")
        || lower.contains("dns")
        || lower.contains("offline")
        || lower.contains("unreachable")
    {
        "ENET"
    } else {
        "EAPI"
    }
}

fn collect_rollout_files(dir: &Path, out: &mut Vec<(PathBuf, i64)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rollout_files(&path, out);
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
            continue;
        }
        let mtime_ms = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        out.push((path, mtime_ms));
    }
}

fn read_tail_lines(path: &Path, max_bytes: u64) -> io::Result<Vec<String>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let seeked = len > max_bytes;
    if seeked {
        file.seek(SeekFrom::Start(len - max_bytes))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut iter = text.lines();
    if seeked {
        let _ = iter.next();
    }
    Ok(iter.map(str::to_owned).collect())
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining > 0 {
            out.extend_from_slice(&chunk[..n.min(remaining)]);
        }
    }
    Ok(out)
}

fn read_trimmed_file(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn first_non_empty_line(s: &str) -> Option<&str> {
    s.lines().map(str::trim).find(|l| !l.is_empty())
}

fn round_tenths(v: f64) -> f64 {
    let r = (v * 10.0).round() / 10.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn usage_err(code: &'static str, message: impl Into<String>) -> UsageError {
    UsageError {
        code,
        message: message.into(),
        status: None,
        retry_after_seconds: None,
    }
}

#[cfg(unix)]
fn configure_isolated_process_group(cmd: &mut Command) {
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn configure_isolated_process_group(_cmd: &mut Command) {}

async fn terminate_process_group(child: &mut Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(p) = pid {
        unsafe {
            let _ = libc::kill(-(p as libc::pid_t), libc::SIGTERM);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;

    if tokio::time::timeout(Duration::from_millis(200), child.wait())
        .await
        .is_err()
    {
        #[cfg(unix)]
        if let Some(p) = pid {
            unsafe {
                let _ = libc::kill(-(p as libc::pid_t), libc::SIGKILL);
            }
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}
