use std::ffi::OsString;
use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::types::{
    format_iso_ms, public_message, public_message_for_backend, Backend, PublicError,
};

const CLAUDE_ARGS: [&str; 4] = ["claude", "daily", "--json", "--breakdown"];
const CODEX_ARGS: [&str; 3] = ["codex", "daily", "--json"];
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_MAX_BUFFER: usize = 32 * 1024 * 1024;
const TTL_MS: i64 = 300_000;
const WINDOW_DAYS: i64 = 7;
const LOG_SAMPLE_LIMIT: usize = 2_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCost {
    pub name: String,
    pub cost: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostPayload {
    pub fetched_at: String,
    pub seven_day_total: f64,
    pub models: Vec<ModelCost>,
    pub stale: bool,
    pub error: Option<PublicError>,
}

#[derive(Clone)]
struct CachedCost {
    at_ms: i64,
    payload: CostPayload,
}

struct BridgeState {
    cached: Option<CachedCost>,
    inflight: Option<watch::Receiver<Option<CostPayload>>>,
    inflight_cancel: Option<watch::Sender<bool>>,
    inflight_task: Option<JoinHandle<()>>,
    logged_at_ms: Option<i64>,
}

struct BridgeInner {
    bin: OsString,
    backend: Backend,
    timeout: Duration,
    max_buffer: usize,
    state: Mutex<BridgeState>,
}

pub struct CostBridge {
    inner: Arc<BridgeInner>,
}

impl CostBridge {
    pub fn new(bin: impl Into<OsString>) -> Self {
        Self::for_backend(bin, Backend::Claude)
    }

    pub fn for_backend(bin: impl Into<OsString>, backend: Backend) -> Self {
        Self {
            inner: Arc::new(BridgeInner {
                bin: bin.into(),
                backend,
                timeout: DEFAULT_TIMEOUT,
                max_buffer: DEFAULT_MAX_BUFFER,
                state: Mutex::new(BridgeState {
                    cached: None,
                    inflight: None,
                    inflight_cancel: None,
                    inflight_task: None,
                    logged_at_ms: None,
                }),
            }),
        }
    }

    pub fn with_timeout(self, timeout: Duration) -> Self {
        Self {
            inner: Arc::new(BridgeInner {
                bin: self.inner.bin.clone(),
                backend: self.inner.backend,
                timeout,
                max_buffer: self.inner.max_buffer,
                state: Mutex::new(BridgeState {
                    cached: None,
                    inflight: None,
                    inflight_cancel: None,
                    inflight_task: None,
                    logged_at_ms: None,
                }),
            }),
        }
    }

    pub fn with_max_buffer(self, max_buffer: usize) -> Self {
        Self {
            inner: Arc::new(BridgeInner {
                bin: self.inner.bin.clone(),
                backend: self.inner.backend,
                timeout: self.inner.timeout,
                max_buffer,
                state: Mutex::new(BridgeState {
                    cached: None,
                    inflight: None,
                    inflight_cancel: None,
                    inflight_task: None,
                    logged_at_ms: None,
                }),
            }),
        }
    }

    pub async fn get_cost(&self) -> CostPayload {
        self.get_cost_internal(None).await
    }

    pub async fn get_cost_at(&self, now_ms: i64) -> CostPayload {
        self.get_cost_internal(Some(now_ms)).await
    }

    async fn get_cost_internal(&self, now_override: Option<i64>) -> CostPayload {
        let check_ms = now_override.unwrap_or_else(current_epoch_ms);
        if self.inner.backend == Backend::Agy {
            return CostPayload {
                fetched_at: format_iso_ms(check_ms),
                seven_day_total: 0.0,
                models: Vec::new(),
                stale: false,
                error: Some(PublicError {
                    code: "EUNSUPPORTED".to_string(),
                    message: public_message_for_backend(Backend::Agy, "EUNSUPPORTED").to_string(),
                }),
            };
        }
        let mut rx = {
            let mut state = self.inner.state.lock().unwrap();
            if let Some(ref cached) = state.cached {
                if check_ms - cached.at_ms < TTL_MS {
                    return cached.payload.clone();
                }
            }
            let rx = match state.inflight {
                Some(ref existing) => existing.clone(),
                None => {
                    let (tx, rx) = watch::channel(None);
                    let (cancel_tx, cancel_rx) = watch::channel(false);
                    state.inflight = Some(rx.clone());
                    state.inflight_cancel = Some(cancel_tx);
                    let inner = Arc::clone(&self.inner);
                    state.inflight_task = Some(tokio::spawn(async move {
                        run_refresh(inner, tx, cancel_rx, now_override).await;
                    }));
                    rx
                }
            };
            if let Some(ref cached) = state.cached {
                let mut stale_copy = cached.payload.clone();
                stale_copy.stale = true;
                return stale_copy;
            }
            rx
        };

        loop {
            if let Some(payload) = rx.borrow_and_update().clone() {
                return payload;
            }
            if rx.changed().await.is_err() {
                return empty_failure("ECCUSAGE", check_ms);
            }
        }
    }

    pub async fn stop(&self) {
        let (cancel, task) = {
            let mut state = self.inner.state.lock().unwrap();
            (state.inflight_cancel.take(), state.inflight_task.take())
        };
        if let Some(cancel) = cancel {
            let _ = cancel.send(true);
        }
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

struct FailureLog {
    sample: String,
    total_bytes: usize,
}

enum RunOutcome {
    Stdout(Vec<u8>),
    NotFound,
    TimedOut,
    Stopped,
    Failed(FailureLog),
}

async fn run_refresh(
    inner: Arc<BridgeInner>,
    tx: watch::Sender<Option<CostPayload>>,
    cancel_rx: watch::Receiver<bool>,
    now_override: Option<i64>,
) {
    let outcome = execute_ccusage(&inner, cancel_rx).await;
    let done_ms = now_override.unwrap_or_else(current_epoch_ms);

    let payload = match outcome {
        RunOutcome::Stdout(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(json) => {
                let fresh = summarize(&json, done_ms);
                let mut state = inner.state.lock().unwrap();
                state.cached = Some(CachedCost {
                    at_ms: done_ms,
                    payload: fresh.clone(),
                });
                state.inflight = None;
                state.inflight_cancel = None;
                state.inflight_task = None;
                drop(state);
                let _ = tx.send(Some(fresh));
                return;
            }
            Err(_) => build_failure(&inner, "EPARSE", None, done_ms),
        },
        RunOutcome::NotFound => build_failure(&inner, "ENOCCUSAGE", None, done_ms),
        RunOutcome::TimedOut => build_failure(&inner, "ETIMEOUT", None, done_ms),
        RunOutcome::Stopped => build_failure(&inner, "ECCUSAGE", None, done_ms),
        RunOutcome::Failed(detail) => build_failure(&inner, "ECCUSAGE", Some(&detail), done_ms),
    };

    let _ = tx.send(Some(payload));
}

fn build_failure(
    inner: &BridgeInner,
    code: &str,
    detail_to_log: Option<&FailureLog>,
    now_ms: i64,
) -> CostPayload {
    let mut state = inner.state.lock().unwrap();
    if let Some(detail) = detail_to_log {
        let should_log = state
            .logged_at_ms
            .is_none_or(|last| now_ms - last >= TTL_MS);
        if should_log {
            state.logged_at_ms = Some(now_ms);
            eprintln!(
                "ccquota: ccusage failed: {}",
                format_log_sample(&detail.sample, detail.total_bytes)
            );
        }
    }
    let mut base = state
        .cached
        .as_ref()
        .map(|c| c.payload.clone())
        .unwrap_or_else(|| CostPayload {
            fetched_at: format_iso_ms(now_ms),
            seven_day_total: 0.0,
            models: Vec::new(),
            stale: true,
            error: None,
        });
    base.stale = true;
    base.error = Some(PublicError {
        code: code.to_string(),
        message: public_message(code).to_string(),
    });
    state.inflight = None;
    state.inflight_cancel = None;
    state.inflight_task = None;
    base
}

fn empty_failure(code: &str, now_ms: i64) -> CostPayload {
    CostPayload {
        fetched_at: format_iso_ms(now_ms),
        seven_day_total: 0.0,
        models: Vec::new(),
        stale: true,
        error: Some(PublicError {
            code: code.to_string(),
            message: public_message(code).to_string(),
        }),
    }
}

async fn execute_ccusage(inner: &BridgeInner, mut cancel_rx: watch::Receiver<bool>) -> RunOutcome {
    if *cancel_rx.borrow_and_update() {
        return RunOutcome::Stopped;
    }

    let args: &[&str] = match inner.backend {
        Backend::Claude => &CLAUDE_ARGS,
        Backend::Codex => &CODEX_ARGS,
        Backend::Agy => return RunOutcome::Stopped,
    };

    let mut cmd = Command::new(&inner.bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return RunOutcome::NotFound,
        Err(e) => return RunOutcome::Failed(plain_failure_log(e.to_string())),
    };

    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let max_buffer = inner.max_buffer;

    let mut stdout_task = tokio::spawn(read_stdout_capped(stdout, max_buffer));
    let mut stderr_task = tokio::spawn(read_stderr_sample(stderr, LOG_SAMPLE_LIMIT));

    enum WaitExit {
        Completed(
            Result<io::Result<Option<Vec<u8>>>, tokio::task::JoinError>,
            io::Result<std::process::ExitStatus>,
        ),
        TimedOut,
        Cancelled,
    }

    let deadline = tokio::time::Instant::now() + inner.timeout;

    let exit = tokio::select! {
        out_res = &mut stdout_task => match out_res {
            Ok(Ok(Some(bytes))) => {
                tokio::select! {
                    status = child.wait() => WaitExit::Completed(Ok(Ok(Some(bytes))), status),
                    _ = tokio::time::sleep_until(deadline) => WaitExit::TimedOut,
                    _ = wait_for_cancel(&mut cancel_rx) => WaitExit::Cancelled,
                }
            }
            Ok(Ok(None)) => {
                terminate_child(&mut child, pid).await;
                WaitExit::Completed(Ok(Ok(None)), Ok(default_exit_status()))
            }
            other => {
                tokio::select! {
                    status = child.wait() => WaitExit::Completed(other, status),
                    _ = tokio::time::sleep_until(deadline) => WaitExit::TimedOut,
                    _ = wait_for_cancel(&mut cancel_rx) => WaitExit::Cancelled,
                }
            }
        },
        _ = tokio::time::sleep_until(deadline) => WaitExit::TimedOut,
        _ = wait_for_cancel(&mut cancel_rx) => WaitExit::Cancelled,
    };

    match exit {
        WaitExit::TimedOut => {
            terminate_child(&mut child, pid).await;
            stdout_task.abort();
            stderr_task.abort();
            RunOutcome::TimedOut
        }
        WaitExit::Cancelled => {
            terminate_child(&mut child, pid).await;
            stdout_task.abort();
            stderr_task.abort();
            RunOutcome::Stopped
        }
        WaitExit::Completed(stdout_res, status_res) => {
            let (stderr_sample, stderr_total) =
                match tokio::time::timeout(Duration::from_millis(100), &mut stderr_task).await {
                    Ok(Ok(pair)) => pair,
                    _ => {
                        stderr_task.abort();
                        (Vec::new(), 0)
                    }
                };
            match (stdout_res, status_res) {
                (Ok(Ok(None)), _) => RunOutcome::Failed(plain_failure_log(format!(
                    "stdout exceeded maxBuffer ({max_buffer} bytes)"
                ))),
                (Ok(Err(e)), _) => RunOutcome::Failed(plain_failure_log(e.to_string())),
                (Err(e), _) => RunOutcome::Failed(plain_failure_log(e.to_string())),
                (_, Err(e)) => RunOutcome::Failed(plain_failure_log(e.to_string())),
                (Ok(Ok(Some(bytes))), Ok(status)) if status.success() => {
                    if *cancel_rx.borrow() {
                        RunOutcome::Stopped
                    } else {
                        RunOutcome::Stdout(bytes)
                    }
                }
                (Ok(Ok(Some(_))), Ok(status)) => {
                    if *cancel_rx.borrow() {
                        RunOutcome::Stopped
                    } else if stderr_total > 0 {
                        let sample = String::from_utf8_lossy(&stderr_sample)
                            .trim_end_matches(['\r', '\n'])
                            .to_string();
                        RunOutcome::Failed(FailureLog {
                            sample,
                            total_bytes: stderr_total,
                        })
                    } else {
                        RunOutcome::Failed(plain_failure_log(format!(
                            "ccusage exited with {status}"
                        )))
                    }
                }
            }
        }
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow_and_update() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow_and_update() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn terminate_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    if let Some(p) = pid {
        send_sigterm(p);
    }
    if tokio::time::timeout(Duration::from_millis(150), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

#[cfg(unix)]
fn default_exit_status() -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(1 << 8)
}

#[cfg(not(unix))]
fn default_exit_status() -> std::process::ExitStatus {
    std::process::Command::new("cmd")
        .args(["/C", "exit 1"])
        .status()
        .unwrap()
}

fn plain_failure_log(msg: String) -> FailureLog {
    let total_bytes = msg.len();
    FailureLog {
        sample: msg,
        total_bytes,
    }
}

async fn read_stdout_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(Some(out));
        }
        if out.len() + n > max_bytes {
            return Ok(None);
        }
        out.extend_from_slice(&chunk[..n]);
    }
}

async fn read_stderr_sample<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    sample_limit: usize,
) -> (Vec<u8>, usize) {
    let mut sample = Vec::new();
    let mut total = 0usize;
    let mut chunk = [0u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                total += n;
                if sample.len() < sample_limit + 4 {
                    let take = ((sample_limit + 4) - sample.len()).min(n);
                    sample.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    (sample, total)
}

fn format_log_sample(sample: &str, total_bytes: usize) -> String {
    if total_bytes > LOG_SAMPLE_LIMIT || sample.len() > LOG_SAMPLE_LIMIT {
        let prefix = truncate_utf8(sample, LOG_SAMPLE_LIMIT);
        format!("{prefix}… ({total_bytes} bytes)")
    } else {
        sample.to_string()
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn summarize(json: &serde_json::Value, now_ms: i64) -> CostPayload {
    // ccusage groups daily rows by local YYYY-MM-DD, not UTC.
    let since = local_date(now_ms - (WINDOW_DAYS - 1) * 86_400_000);
    let mut by_model: Vec<(String, f64)> = Vec::new();
    let mut total = 0.0;

    if let Some(daily) = json.get("daily").and_then(|v| v.as_array()) {
        for day in daily {
            let Some(date) = day.get("date").and_then(|v| v.as_str()) else {
                continue;
            };
            if date < since.as_str() {
                continue;
            }
            let day_cost = finite_number(day.get("totalCost").or_else(|| day.get("costUSD")));
            total += day_cost;
            if let Some(models) = day.get("modelBreakdowns").and_then(|v| v.as_array()) {
                for model in models {
                    let Some(name) = model.get("modelName").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let cost = finite_number(model.get("cost").or_else(|| model.get("costUSD")));
                    add_model_cost(&mut by_model, name, cost);
                }
            } else if let Some(models_obj) = day.get("models").and_then(|v| v.as_object()) {
                let mut explicit_any = false;
                let mut weights: Vec<(&str, f64)> = Vec::with_capacity(models_obj.len());
                for (name, stats) in models_obj {
                    let explicit = stats
                        .get("cost")
                        .or_else(|| stats.get("costUSD"))
                        .and_then(|v| v.as_f64())
                        .filter(|v| v.is_finite());
                    if let Some(cost) = explicit {
                        explicit_any = true;
                        add_model_cost(&mut by_model, name, cost);
                    } else {
                        let tokens = finite_number(stats.get("totalTokens")).max(
                            finite_number(stats.get("inputTokens"))
                                + finite_number(stats.get("outputTokens")),
                        );
                        weights.push((name.as_str(), tokens));
                    }
                }
                if !explicit_any && !weights.is_empty() && day_cost > 0.0 {
                    let total_weight: f64 = weights.iter().map(|(_, w)| *w).sum();
                    let denom = if total_weight > 0.0 {
                        total_weight
                    } else {
                        weights.len() as f64
                    };
                    for (name, w) in weights {
                        let share = if total_weight > 0.0 {
                            w / denom
                        } else {
                            1.0 / denom
                        };
                        add_model_cost(&mut by_model, name, day_cost * share);
                    }
                }
            }
        }
    }

    let mut models: Vec<ModelCost> = by_model
        .into_iter()
        .map(|(name, cost)| ModelCost {
            name,
            cost: cents(cost),
        })
        .collect();
    models.sort_by(|a, b| b.cost.total_cmp(&a.cost));

    CostPayload {
        fetched_at: format_iso_ms(now_ms),
        seven_day_total: cents(total),
        models,
        stale: false,
        error: None,
    }
}

fn add_model_cost(by_model: &mut Vec<(String, f64)>, name: &str, cost: f64) {
    if let Some(existing) = by_model.iter_mut().find(|(n, _)| n == name) {
        existing.1 += cost;
    } else {
        by_model.push((name.to_string(), cost));
    }
}

fn finite_number(val: Option<&serde_json::Value>) -> f64 {
    val.and_then(|v| v.as_f64())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

fn local_date(epoch_ms: i64) -> String {
    Local
        .timestamp_millis_opt(epoch_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

fn cents(n: f64) -> f64 {
    if !n.is_finite() {
        return 0.0;
    }
    let rounded = (n * 100.0 + 0.5).floor() / 100.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn current_epoch_ms() -> i64 {
    Utc::now().timestamp_millis()
}

#[cfg(unix)]
fn send_sigterm(pid: u32) {
    unsafe {
        let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

#[cfg(not(unix))]
fn send_sigterm(_pid: u32) {}
