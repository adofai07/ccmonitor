use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::credentials::{poll_account_key, read_credentials};
use crate::fit::{fit_slot, FitResult, Sample, HISTORY_CAPACITY, HISTORY_KEPT};
use crate::paths::{cache_dir, Env};
use crate::providers::{empty_quota_for_backend, slot_keys_for_backend};
use crate::statusline::{read_report, report_prefix, FRESH_MS};
use crate::types::{
    format_iso_ms, parse_iso_ms, public_message_for_backend, Backend, PublicError, Report,
};
use crate::usage::{
    fetch_usage, normalize, report_conflicts, seconds_until, with_held, with_report, PlanInfo,
    Quota, UsageError, FUTURE_SLACK_MS, USAGE_URL,
};

pub const DEFAULT_INTERVAL_MS: u64 = 120_000;

const JITTER: f64 = 0.1;
const BACKOFF_MS: [u64; 4] = [30_000, 60_000, 120_000, 300_000];
const SLOT_LOCK_STALE_MS: i64 = 5_000;
const RATE_LIMIT_BACKOFF_MS: u64 = 300_000;
const RATE_LIMIT_MAX_MS: u64 = 900_000;
const REPORT_FRESH_MS: i64 = FRESH_MS;
const REPORT_CHECK_MS: u64 = 2_000;
const REPORT_KEEP_MS: i64 = 8 * 24 * 3_600_000;
const REPORT_SWEEP_MS: i64 = 3_600_000;
const GAP_INTERVALS: u64 = 6;
const BROADCAST_CAPACITY: usize = 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    #[serde(default)]
    pub backend: Backend,
    #[serde(flatten)]
    pub quota: Quota,
    pub source: Option<String>,
    pub stale: bool,
    pub has_data: bool,
    pub booted_at: String,
    pub stale_since: Option<String>,
    pub stale_seconds: Option<i64>,
    pub last_error: Option<PublicError>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySpan {
    pub span_seconds: f64,
    pub kept_from: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPayload {
    pub samples: Vec<Sample>,
    pub interval_ms: u64,
    pub capacity: usize,
    #[serde(flatten)]
    pub span: Option<HistorySpan>,
    pub limits: Vec<FitResult>,
}

#[derive(Clone, Debug)]
pub enum PollerEvent {
    Update(QuotaSnapshot),
    Error {
        code: String,
        detail: String,
        snapshot: QuotaSnapshot,
    },
}

#[async_trait::async_trait]
pub trait QuotaFetcher: Send + Sync {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError>;

    async fn fetch_with_source(&self, env: &Env) -> Result<(Quota, &'static str), UsageError> {
        self.fetch(env).await.map(|q| (q, "poll"))
    }

    fn account_key(&self, env: &Env) -> String {
        poll_account_key(env)
    }
}

pub struct HttpQuotaFetcher {
    client: reqwest::Client,
    url: String,
}

impl HttpQuotaFetcher {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            url: USAGE_URL.to_string(),
        }
    }

    pub fn with_url(client: reqwest::Client, url: String) -> Self {
        Self { client, url }
    }
}

#[async_trait::async_trait]
impl QuotaFetcher for HttpQuotaFetcher {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError> {
        let creds = read_credentials(env)?;
        let raw = fetch_usage(&self.client, &self.url, &creds).await?;
        let now_ms = now_epoch_ms();
        Ok(normalize(
            Some(&raw),
            PlanInfo {
                subscription_type: creds.subscription_type,
                rate_limit_tier: creds.rate_limit_tier,
            },
            env.ccquota_raw,
            now_ms,
        ))
    }
}

#[derive(Clone, Debug)]
pub struct PollerConfig {
    pub env: Env,
    pub interval_ms: u64,
    pub capacity: usize,
}

struct PollerInner {
    state: Mutex<PollerState>,
    fetcher: Arc<dyn QuotaFetcher>,
    tx: broadcast::Sender<PollerEvent>,
}

struct PollerState {
    backend: Backend,
    env: Env,
    interval_ms: u64,
    capacity: usize,
    last: Option<Quota>,
    booted_at: String,
    stale_since: Option<String>,
    last_error: Option<PublicError>,
    running: bool,
    generation: u64,
    in_flight: bool,
    last_request_at: i64,
    account: String,
    history_path: PathBuf,
    slot_path: PathBuf,
    slot_lock: PathBuf,
    penalty_path: PathBuf,
    penalty_until: i64,
    failures: u32,
    kept: Vec<Sample>,
    samples: Vec<Sample>,
    report: Option<Report>,
    report_seen: HashMap<String, (i128, u64)>,
    swept_at: i64,
    polled_once: bool,
    source: Option<String>,
    poll_task: Option<JoinHandle<()>>,
    report_task: Option<JoinHandle<()>>,
    cover_task: Option<JoinHandle<()>>,
}

struct InFlightGuard<'a>(&'a Mutex<PollerState>);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut st) = self.0.lock() {
            st.in_flight = false;
        }
    }
}

struct SavedPenalty {
    until: i64,
    failures: u32,
    error: Option<PublicError>,
    since: Option<i64>,
}

#[derive(Clone)]
pub struct QuotaPoller {
    inner: Arc<PollerInner>,
}

impl QuotaPoller {
    pub fn new(config: PollerConfig, fetcher: Arc<dyn QuotaFetcher>) -> Self {
        Self::new_for_backend(config, Backend::Claude, fetcher)
    }

    pub fn new_for_backend(
        config: PollerConfig,
        backend: Backend,
        fetcher: Arc<dyn QuotaFetcher>,
    ) -> Self {
        let now_ms = now_epoch_ms();
        let interval_ms = if config.interval_ms > 0 {
            config.interval_ms
        } else {
            config
                .env
                .ccquota_interval_ms
                .unwrap_or(DEFAULT_INTERVAL_MS)
        };
        let capacity = if config.capacity > 0 {
            config.capacity
        } else {
            HISTORY_CAPACITY
        };

        let account = fetcher.account_key(&config.env);
        let dir = cache_dir(&config.env);
        let _ = fs::create_dir_all(&dir);
        let (history_path, slot_path, slot_lock, penalty_path) =
            cache_paths_for(&dir, backend, &account);

        let penalty = load_penalty(&penalty_path, backend, now_ms);
        let (stale_since, last_error) = if penalty.until > now_ms {
            match penalty.error {
                Some(err) => (
                    Some(format_iso_ms(penalty.since.unwrap_or(now_ms))),
                    Some(err),
                ),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        let kept = load_history(&history_path, HISTORY_KEPT);
        let samples = tail_samples(&kept, capacity);
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);

        let state = PollerState {
            backend,
            env: config.env,
            interval_ms,
            capacity,
            last: None,
            booted_at: format_iso_ms(now_ms),
            stale_since,
            last_error,
            running: false,
            generation: 0,
            in_flight: false,
            last_request_at: 0,
            account,
            history_path,
            slot_path,
            slot_lock,
            penalty_path,
            penalty_until: penalty.until,
            failures: penalty.failures,
            kept,
            samples,
            report: None,
            report_seen: HashMap::new(),
            swept_at: 0,
            polled_once: false,
            source: None,
            poll_task: None,
            report_task: None,
            cover_task: None,
        };

        Self {
            inner: Arc::new(PollerInner {
                state: Mutex::new(state),
                fetcher,
                tx,
            }),
        }
    }

    pub fn backend(&self) -> Backend {
        self.inner.state.lock().unwrap().backend
    }

    pub fn start(&self) {
        let (gen, watch_statusline) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.running {
                return;
            }
            st.running = true;
            st.generation = st.generation.wrapping_add(1);
            (st.generation, st.backend == Backend::Claude)
        };

        if watch_statusline {
            self.check_report(now_epoch_ms());
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let report_handle = if watch_statusline {
            let report_poller = self.clone();
            Some(handle.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(REPORT_CHECK_MS));
                interval.tick().await;
                loop {
                    interval.tick().await;
                    if !report_poller.is_active_gen(gen) {
                        break;
                    }
                    report_poller.check_report(now_epoch_ms());
                }
            }))
        } else {
            None
        };

        let poll_poller = self.clone();
        let poll_handle = handle.spawn(async move {
            loop {
                if !poll_poller.is_active_gen(gen) {
                    break;
                }
                let delay = poll_poller.run_tick().await;
                if !poll_poller.is_active_gen(gen) {
                    break;
                }
                let sleep_ms = delay.unwrap_or_else(|| {
                    let st = poll_poller.inner.state.lock().unwrap();
                    jitter_ms(st.interval_ms)
                });
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
        });

        let mut st = self.inner.state.lock().unwrap();
        if st.running && st.generation == gen {
            st.report_task = report_handle;
            st.poll_task = Some(poll_handle);
        } else {
            if let Some(rh) = report_handle {
                rh.abort();
            }
            poll_handle.abort();
        }
    }

    pub fn stop(&self) {
        let (poll_task, report_task, cover_task) = {
            let mut st = self.inner.state.lock().unwrap();
            st.running = false;
            st.generation = st.generation.wrapping_add(1);
            (
                st.poll_task.take(),
                st.report_task.take(),
                st.cover_task.take(),
            )
        };
        if let Some(h) = poll_task {
            h.abort();
        }
        if let Some(h) = report_task {
            h.abort();
        }
        if let Some(h) = cover_task {
            h.abort();
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PollerEvent> {
        self.inner.tx.subscribe()
    }

    pub fn snapshot(&self, now_ms: i64) -> QuotaSnapshot {
        let st = self.inner.state.lock().unwrap();
        build_snapshot(&st, now_ms)
    }

    pub fn history(&self, now_ms: i64) -> HistoryPayload {
        let st = self.inner.state.lock().unwrap();
        let limits = fit_all_limits(&st, now_ms);
        HistoryPayload {
            samples: st.samples.clone(),
            interval_ms: st.interval_ms,
            capacity: st.capacity,
            span: None,
            limits,
        }
    }

    pub fn history_span(&self, span_seconds: f64, now_ms: i64) -> HistoryPayload {
        let st = self.inner.state.lock().unwrap();
        let span_ms = (span_seconds * 1_000.0).round() as i64;
        let samples = history_since(&st.kept, span_ms, now_ms);
        let kept_from = kept_from(&st.kept, now_ms);
        let limits = fit_all_limits(&st, now_ms);
        HistoryPayload {
            samples,
            interval_ms: st.interval_ms,
            capacity: st.capacity,
            span: Some(HistorySpan {
                span_seconds,
                kept_from,
            }),
            limits,
        }
    }

    pub fn check_report(&self, now_ms: i64) {
        let (dir, prefix, sweep) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.backend != Backend::Claude {
                return;
            }
            let do_sweep = st.swept_at == 0 || now_ms - st.swept_at > REPORT_SWEEP_MS;
            if do_sweep {
                st.swept_at = now_ms;
            }
            (cache_dir(&st.env), report_prefix(&st.account), do_sweep)
        };

        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };

        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.starts_with(&prefix) || !name.ends_with(".json") {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let (mtime_ms, mtime_ns) = metadata_mtime(&meta);
            if sweep && mtime_ms.is_some_and(|m| now_ms - m > REPORT_KEEP_MS) {
                let _ = fs::remove_file(&path);
                let mut st = self.inner.state.lock().unwrap();
                st.report_seen.remove(name);
                continue;
            }

            let seen_key = (mtime_ns, meta.len());
            {
                let st = self.inner.state.lock().unwrap();
                if st.report_seen.get(name) == Some(&seen_key) {
                    continue;
                }
            }

            let Some(report) = read_report(&path) else {
                continue;
            };

            let maybe_snap = {
                let mut st = self.inner.state.lock().unwrap();
                st.report_seen.insert(name.to_string(), seen_key);
                ingest_report(&mut st, Arc::downgrade(&self.inner), report, now_ms)
            };
            if let Some(snap) = maybe_snap {
                let _ = self.inner.tx.send(PollerEvent::Update(snap));
            }
        }
    }

    pub async fn tick_once(&self) {
        let _ = self.run_tick().await;
    }

    pub fn account(&self) -> String {
        self.inner.state.lock().unwrap().account.clone()
    }

    fn is_active_gen(&self, gen: u64) -> bool {
        let st = self.inner.state.lock().unwrap();
        st.running && st.generation == gen
    }

    async fn run_tick(&self) -> Option<u64> {
        let (env, backend) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.in_flight {
                return None;
            }
            st.in_flight = true;
            (st.env.clone(), st.backend)
        };
        let _guard = InFlightGuard(&self.inner.state);

        let mut now_ms = now_epoch_ms();
        let next_key = self.inner.fetcher.account_key(&env);
        {
            let mut st = self.inner.state.lock().unwrap();
            follow_account(&mut st, &next_key, false, now_ms);
        }

        loop {
            let wait_or_reported = {
                let mut st = self.inner.state.lock().unwrap();
                if st.backend == Backend::Claude && is_reported(&st, now_ms) {
                    let delay = jitter_ms(st.interval_ms);
                    let snap = build_snapshot(&st, now_ms);
                    drop(st);
                    let _ = self.inner.tx.send(PollerEvent::Update(snap));
                    return Some(delay);
                }
                claim_slot(&mut st, now_ms)
            };
            if wait_or_reported == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(wait_or_reported)).await;
            now_ms = now_epoch_ms();
        }

        let fetched = match self.inner.fetcher.fetch_with_source(&env).await {
            Ok(pair) => Ok(pair),
            Err(err) if err.code == "EAUTH" && backend == Backend::Claude => {
                self.inner.fetcher.fetch_with_source(&env).await
            }
            Err(err) => Err(err),
        };

        let finish_now = now_epoch_ms();
        let post_key = self.inner.fetcher.account_key(&env);
        match fetched {
            Ok((quota, source)) => {
                let (delay, snap) = {
                    let mut st = self.inner.state.lock().unwrap();
                    let switched = follow_account(&mut st, &post_key, true, finish_now);
                    let mut next = if switched || st.backend == Backend::Agy {
                        quota
                    } else {
                        with_held(&quota, st.last.as_ref(), finish_now)
                    };
                    if st.backend == Backend::Claude && report_fresh(st.report.as_ref(), finish_now)
                    {
                        if let Some(ref rep) = st.report {
                            next = with_report(Some(&next), rep, finish_now);
                        }
                    }
                    st.last = Some(next.clone());
                    st.stale_since = None;
                    st.last_error = None;
                    st.failures = 0;
                    st.penalty_until = 0;
                    st.polled_once = true;
                    st.source = Some(source.to_string());
                    clear_penalty(&st.penalty_path);
                    record_sample(&mut st, &next, finish_now);
                    let delay = jitter_ms(st.interval_ms);
                    let snap = build_snapshot(&st, finish_now);
                    (delay, snap)
                };
                let _ = self.inner.tx.send(PollerEvent::Update(snap));
                Some(delay)
            }
            Err(err) => {
                let code_str = if err.code.is_empty() {
                    "EUNKNOWN"
                } else {
                    err.code
                };
                let pub_err = PublicError {
                    code: code_str.to_string(),
                    message: public_message_for_backend(backend, code_str).to_string(),
                };
                let (delay, snap) = {
                    let mut st = self.inner.state.lock().unwrap();
                    if st.stale_since.is_none() {
                        st.stale_since = Some(format_iso_ms(finish_now));
                    }
                    st.last_error = Some(pub_err.clone());
                    st.failures = st.failures.saturating_add(1);
                    let delay = if code_str == "ERATE" {
                        let retry_ms = err
                            .retry_after_seconds
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .map(|s| (s * 1_000.0).round() as u64)
                            .unwrap_or(0);
                        retry_ms.clamp(RATE_LIMIT_BACKOFF_MS, RATE_LIMIT_MAX_MS)
                    } else {
                        let idx = (st.failures as usize - 1).min(BACKOFF_MS.len() - 1);
                        full_jitter_ms(BACKOFF_MS[idx])
                    };
                    st.penalty_until = finish_now + (delay as i64);
                    let since_ms = st
                        .stale_since
                        .as_deref()
                        .and_then(parse_iso_ms)
                        .unwrap_or(finish_now);
                    save_penalty(
                        &st.penalty_path,
                        st.penalty_until,
                        st.failures,
                        &pub_err,
                        since_ms,
                    );
                    let snap = build_snapshot(&st, finish_now);
                    (delay, snap)
                };
                let _ = self.inner.tx.send(PollerEvent::Error {
                    code: code_str.to_string(),
                    detail: err.message,
                    snapshot: snap,
                });
                Some(delay)
            }
        }
    }
}

fn ingest_report(
    st: &mut PollerState,
    weak_inner: Weak<PollerInner>,
    report: Report,
    now_ms: i64,
) -> Option<QuotaSnapshot> {
    if report.at - now_ms > FUTURE_SLACK_MS {
        return None;
    }
    if st
        .report
        .as_ref()
        .is_some_and(|r| r.at - now_ms > FUTURE_SLACK_MS)
    {
        st.report = None;
    }
    if now_ms - report.at >= REPORT_FRESH_MS {
        return None;
    }
    if st.report.as_ref().is_some_and(|r| report.at <= r.at) {
        return None;
    }
    if report_conflicts(st.last.as_ref(), &report, now_ms) {
        return None;
    }

    let mut updated = with_report(st.last.as_ref(), &report, now_ms);
    if st.env.ccquota_raw && updated.raw.is_none() {
        updated.raw = Some(Value::Null);
    }
    let report_at = report.at;
    st.report = Some(report);
    st.last = Some(updated.clone());
    st.source = Some("statusline".to_string());

    let should_record = st
        .samples
        .last()
        .is_none_or(|last| report_at - last.t >= st.interval_ms as i64);
    if should_record {
        record_sample(st, &updated, report_at);
    }

    arm_cover_end(st, weak_inner, report_at, now_ms);
    Some(build_snapshot(st, now_ms))
}

fn arm_cover_end(st: &mut PollerState, weak_inner: Weak<PollerInner>, report_at: i64, now_ms: i64) {
    if let Some(prev) = st.cover_task.take() {
        prev.abort();
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let wait_ms = (report_at + REPORT_FRESH_MS - now_ms).max(0) as u64 + 50;
    let min_wake_ms = now_ms + (wait_ms as i64);
    st.cover_task = Some(handle.spawn(async move {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        let Some(inner) = weak_inner.upgrade() else {
            return;
        };
        let wake_now = now_epoch_ms().max(min_wake_ms);
        let maybe_snap = {
            let mut st = inner.state.lock().unwrap();
            st.cover_task = None;
            st.stale_since
                .as_ref()
                .map(|_| build_snapshot(&st, wake_now))
        };
        if let Some(snap) = maybe_snap {
            let _ = inner.tx.send(PollerEvent::Update(snap));
        }
    }));
}

fn cache_paths_for(
    dir: &Path,
    backend: Backend,
    account: &str,
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    match backend {
        Backend::Claude => (
            dir.join(format!("history-{account}.jsonl")),
            dir.join("last-request"),
            dir.join("last-request.lock"),
            dir.join(format!("backoff-{account}.json")),
        ),
        other => {
            let tag = other.as_str();
            (
                dir.join(format!("history-{tag}-{account}.jsonl")),
                dir.join(format!("last-request-{tag}")),
                dir.join(format!("last-request-{tag}.lock")),
                dir.join(format!("backoff-{tag}-{account}.json")),
            )
        }
    }
}

fn follow_account(st: &mut PollerState, key: &str, keep_last: bool, now_ms: i64) -> bool {
    if key == st.account {
        return false;
    }
    let dir = cache_dir(&st.env);
    st.account = key.to_string();
    let (history_path, _, _, penalty_path) = cache_paths_for(&dir, st.backend, key);
    st.history_path = history_path;
    st.penalty_path = penalty_path;
    st.kept = load_history(&st.history_path, HISTORY_KEPT);
    st.samples = tail_samples(&st.kept, st.capacity);
    st.report = None;
    st.report_seen.clear();
    if let Some(h) = st.cover_task.take() {
        h.abort();
    }
    st.polled_once = false;
    st.source = None;

    if !keep_last {
        st.last = None;
        let penalty = load_penalty(&st.penalty_path, st.backend, now_ms);
        st.penalty_until = penalty.until;
        st.failures = penalty.failures;
        if penalty.until > now_ms {
            st.last_error = penalty.error;
            st.stale_since = st
                .last_error
                .as_ref()
                .map(|_| format_iso_ms(penalty.since.unwrap_or(now_ms)));
        } else {
            st.stale_since = None;
            st.last_error = None;
        }
    }
    true
}

fn claim_slot(st: &mut PollerState, now_ms: i64) -> u64 {
    if st.penalty_until > now_ms {
        return (st.penalty_until - now_ms).min(RATE_LIMIT_MAX_MS as i64) as u64;
    }
    let min_gap = min_request_gap_ms(st.interval_ms);
    let held = (min_gap - (now_ms - st.last_request_at)).max(0) as u64;

    if let Some(parent) = st.slot_lock.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let lock_file = match try_open_lock(&st.slot_lock) {
        Ok(file) => file,
        Err(_) => {
            if is_lock_stale(&st.slot_lock, now_ms) {
                let _ = fs::remove_file(&st.slot_lock);
                match try_open_lock(&st.slot_lock) {
                    Ok(file) => file,
                    Err(_) => return held,
                }
            } else {
                return held;
            }
        }
    };

    drop(lock_file);
    let result = {
        let last = fs::read_to_string(&st.slot_path)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0);
        let wait = min_gap - (now_ms - last);
        if wait > 0 {
            wait as u64
        } else {
            let _ = fs::write(&st.slot_path, now_ms.to_string());
            st.last_request_at = now_ms;
            0
        }
    };
    let _ = fs::remove_file(&st.slot_lock);
    result
}

fn try_open_lock(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn is_lock_stale(path: &Path, now_ms: i64) -> bool {
    fs::metadata(path)
        .ok()
        .and_then(|m| metadata_mtime(&m).0)
        .is_some_and(|mtime_ms| now_ms - mtime_ms > SLOT_LOCK_STALE_MS)
}

fn build_snapshot(st: &PollerState, now_ms: i64) -> QuotaSnapshot {
    let mut quota = st
        .last
        .clone()
        .unwrap_or_else(|| empty_quota_for_backend(st.backend, st.env.ccquota_raw, now_ms));
    for limit in &mut quota.limits {
        limit.resets_in_seconds = seconds_until(limit.resets_at.as_deref(), now_ms);
    }

    let covered = st.backend == Backend::Claude && report_covers(st, now_ms);
    let mut stale_since = if covered {
        None
    } else {
        st.stale_since.clone()
    };
    if let (Some(ref since_iso), Some(ref rep)) = (&stale_since, &st.report) {
        let cover_end = now_ms.min(rep.at + REPORT_FRESH_MS);
        if let Some(since_ms) = parse_iso_ms(since_iso) {
            if cover_end > since_ms {
                stale_since = Some(format_iso_ms(cover_end));
            }
        }
    }

    let since = stale_since
        .as_deref()
        .or_else(|| st.last.is_none().then_some(st.booted_at.as_str()));
    let stale_seconds = since.and_then(parse_iso_ms).map(|since_ms| {
        if now_ms <= since_ms {
            0
        } else {
            (now_ms.saturating_sub(since_ms).saturating_add(500)) / 1_000
        }
    });

    QuotaSnapshot {
        backend: st.backend,
        quota,
        source: st.last.as_ref().and_then(|_| st.source.clone()),
        stale: st.last.is_none() || stale_since.is_some(),
        has_data: st.last.is_some(),
        booted_at: st.booted_at.clone(),
        stale_since,
        stale_seconds,
        last_error: if covered { None } else { st.last_error.clone() },
    }
}

fn is_reported(st: &PollerState, now_ms: i64) -> bool {
    st.polled_once
        && report_covers(st, now_ms)
        && !(st.stale_since.is_some() && st.penalty_until <= now_ms)
}

fn report_fresh(report: Option<&Report>, now_ms: i64) -> bool {
    let Some(r) = report else {
        return false;
    };
    let age = now_ms - r.at;
    age < REPORT_FRESH_MS && age > -FUTURE_SLACK_MS
}

fn report_covers(st: &PollerState, now_ms: i64) -> bool {
    if !report_fresh(st.report.as_ref(), now_ms) {
        return false;
    }
    let Some(ref last) = st.last else {
        return true;
    };
    !last.limits.iter().any(|l| {
        matches!(l.key.as_str(), "session" | "weekly")
            && l.percent.is_some_and(f64::is_finite)
            && l.resets_at
                .as_deref()
                .and_then(parse_iso_ms)
                .is_some_and(|reset_ms| reset_ms <= now_ms)
    })
}

fn fit_all_limits(st: &PollerState, now_ms: i64) -> Vec<FitResult> {
    let max_gap = max_gap_ms(st.interval_ms);
    let keys = slot_keys_for_backend(st.backend);
    keys.iter()
        .enumerate()
        .map(|(slot_idx, &key)| {
            let resets_at = st
                .last
                .as_ref()
                .and_then(|q| q.limits.iter().find(|l| l.key == key))
                .and_then(|l| l.resets_at.as_deref());
            fit_slot(&st.samples, slot_idx, key, resets_at, max_gap, now_ms)
        })
        .collect()
}

fn record_sample(st: &mut PollerState, quota: &Quota, t_ms: i64) {
    let keys = slot_keys_for_backend(st.backend);
    let p = keys.map(|key| {
        quota
            .limits
            .iter()
            .find(|l| l.key == key)
            .and_then(|l| l.percent)
            .filter(|v| v.is_finite())
    });
    let sample = Sample { t: t_ms, p };

    st.samples.push(sample.clone());
    if st.samples.len() > st.capacity {
        let excess = st.samples.len() - st.capacity;
        st.samples.drain(0..excess);
    }

    st.kept.push(sample.clone());
    if st.kept.len() > HISTORY_KEPT {
        let excess = st.kept.len() - HISTORY_KEPT;
        st.kept.drain(0..excess);
    }

    append_sample(&st.history_path, &sample);
}

fn history_since(kept: &[Sample], span_ms: i64, now_ms: i64) -> Vec<Sample> {
    let cutoff = now_ms.saturating_sub(span_ms);
    let mut out: Vec<Sample> = kept
        .iter()
        .filter(|s| s.t >= cutoff && s.t <= now_ms)
        .cloned()
        .collect();
    out.sort_by_key(|s| s.t);
    out.dedup_by_key(|s| s.t);
    out
}

fn kept_from(kept: &[Sample], now_ms: i64) -> Option<i64> {
    kept.iter().filter(|s| s.t <= now_ms).map(|s| s.t).min()
}

fn tail_samples(kept: &[Sample], capacity: usize) -> Vec<Sample> {
    let skip = kept.len().saturating_sub(capacity);
    kept[skip..].to_vec()
}

fn load_history(path: &Path, max_kept: usize) -> Vec<Sample> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect();

    let mut samples = Vec::with_capacity(lines.len().min(max_kept));
    for line in &lines {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(t) = json_finite_i64(val.get("t")) else {
            continue;
        };
        let Some(arr) = val.get("p").and_then(Value::as_array) else {
            continue;
        };
        let p =
            [0usize, 1, 2].map(|i| arr.get(i).and_then(Value::as_f64).filter(|n| n.is_finite()));
        samples.push(Sample { t, p });
    }

    let kept = tail_samples(&samples, max_kept);
    if kept.len() < lines.len() {
        write_history(path, &kept);
    }
    kept
}

fn append_sample(path: &Path, sample: &Sample) {
    let Ok(line) = serde_json::to_string(sample) else {
        return;
    };
    write_cache(path, |p| {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(file, "{line}");
        }
    });
}

fn write_history(path: &Path, samples: &[Sample]) {
    let mut buf = String::new();
    for s in samples {
        if let Ok(line) = serde_json::to_string(s) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    write_cache(path, |p| {
        let _ = fs::write(p, buf.as_bytes());
    });
}

fn load_penalty(path: &Path, backend: Backend, now_ms: i64) -> SavedPenalty {
    let none = SavedPenalty {
        until: 0,
        failures: 0,
        error: None,
        since: None,
    };
    let Ok(bytes) = fs::read(path) else {
        return none;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return none;
    };
    let Some(obj) = val.as_object() else {
        return none;
    };
    let Some(until_raw) = json_finite_i64(obj.get("until")) else {
        return none;
    };
    if until_raw <= now_ms {
        return none;
    }

    let until = until_raw.min(now_ms + (RATE_LIMIT_MAX_MS as i64));
    let failures = obj
        .get("failures")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n.floor() as u32)
        .unwrap_or(0);
    let error = obj.get("error").and_then(Value::as_object).map(|err_obj| {
        let code = err_obj
            .get("code")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .unwrap_or("EUNKNOWN");
        PublicError {
            code: code.to_string(),
            message: public_message_for_backend(backend, code).to_string(),
        }
    });
    let since = json_finite_i64(obj.get("since"));

    SavedPenalty {
        until,
        failures,
        error,
        since,
    }
}

fn save_penalty(path: &Path, until: i64, failures: u32, error: &PublicError, since_ms: i64) {
    let payload = serde_json::json!({
        "until": until,
        "failures": failures,
        "error": error,
        "since": since_ms,
    });
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        write_cache(path, |p| {
            let _ = fs::write(p, &bytes);
        });
    }
}

fn clear_penalty(path: &Path) {
    let _ = fs::remove_file(path);
}

fn write_cache(path: &Path, op: impl FnOnce(&Path)) {
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    op(path);
}

fn json_finite_i64(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    v.as_i64()
        .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
}

fn metadata_mtime(meta: &fs::Metadata) -> (Option<i64>, i128) {
    let Ok(modified) = meta.modified() else {
        return (None, 0);
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => (Some(d.as_millis() as i64), d.as_nanos() as i128),
        Err(e) => {
            let d = e.duration();
            (Some(-(d.as_millis() as i64)), -(d.as_nanos() as i128))
        }
    }
}

fn min_request_gap_ms(interval_ms: u64) -> i64 {
    (interval_ms.saturating_add(1) / 2) as i64
}

fn max_gap_ms(interval_ms: u64) -> i64 {
    interval_ms.saturating_mul(GAP_INTERVALS) as i64
}

fn jitter_ms(ms: u64) -> u64 {
    let draw: f64 = rand::thread_rng().gen_range(-1.0..=1.0);
    ((ms as f64) * (1.0 + draw * JITTER)).round().max(0.0) as u64
}

fn full_jitter_ms(ms: u64) -> u64 {
    let draw: f64 = rand::thread_rng().gen_range(0.0..=1.0);
    ((ms as f64) * draw).round().max(0.0) as u64
}

fn now_epoch_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_120s_jitter_stays_within_ten_percent_band() {
        let mut saw_below = false;
        let mut saw_above = false;
        for _ in 0..1_000 {
            let d = jitter_ms(DEFAULT_INTERVAL_MS);
            assert!(
                (108_000..=132_000).contains(&d),
                "jitter {d} outside [108000, 132000]"
            );
            if d < DEFAULT_INTERVAL_MS {
                saw_below = true;
            }
            if d > DEFAULT_INTERVAL_MS {
                saw_above = true;
            }
        }
        assert!(saw_below && saw_above);

        for cap in BACKOFF_MS {
            for _ in 0..200 {
                let d = full_jitter_ms(cap);
                assert!(d <= cap);
            }
        }
    }
}
