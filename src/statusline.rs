use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use chrono::DateTime;
use regex::Regex;
use serde_json::{Map, Value};

use crate::credentials::account_key;
use crate::paths::{cache_dir, claude_dir, lexical_resolve, sha256_prefix, state_dir, Env};
use crate::types::{format_iso_ms, parse_iso_ms, Report, ReportLimit, ReportLimits, ROUNDING};

pub const FRESH_MS: i64 = 300_000;

const MAX_INPUT_BYTES: usize = 1 << 20;
const INPUT_WAIT: Duration = Duration::from_millis(2_000);
const PROMPT_CACHE_SINCE: (u64, u64, u64) = (2, 1, 251);
const SESSION_HEX_LEN: usize = 12;
const MARK_FILENAME: &str = "statusline-installed.json";
const MAX_JS_DATE_MS: f64 = 8_640_000_000_000_000.0;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static FEEDS_OURS_RE: OnceLock<Regex> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusLineOutcome {
    Installed,
    Updated,
    Present,
    Theirs,
    Feeds,
    Removed,
    Invalid,
    Busy,
    Failed,
    Off,
    NoClaude,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnsureResult {
    pub outcome: StatusLineOutcome,
    pub hooks_off: bool,
    pub code: Option<String>,
}

impl EnsureResult {
    fn only(outcome: StatusLineOutcome) -> Self {
        Self {
            outcome,
            hooks_off: false,
            code: None,
        }
    }

    fn with_hooks(outcome: StatusLineOutcome, hooks_off: bool) -> Self {
        Self {
            outcome,
            hooks_off,
            code: None,
        }
    }

    fn failed(code: impl Into<String>) -> Self {
        Self {
            outcome: StatusLineOutcome::Failed,
            hooks_off: false,
            code: Some(code.into()),
        }
    }
}

pub fn report_prefix(account: &str) -> String {
    format!("statusline-{account}-")
}

pub fn report_path(env: &Env, account: &str, session_id: Option<&str>) -> PathBuf {
    let key = session_id
        .filter(|s| !s.is_empty())
        .map(|s| sha256_prefix(s, SESSION_HEX_LEN))
        .unwrap_or_else(|| "nosession".to_string());
    cache_dir(env).join(format!("{}{key}.json", report_prefix(account)))
}

pub fn read_report(path: &Path) -> Option<Report> {
    let bytes = fs::read(path).ok()?;
    let raw: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = raw.as_object()?;
    if obj.get("v").and_then(Value::as_u64) != Some(2) {
        return None;
    }
    let at = json_i64(obj.get("at")?)?;
    let raw_limits = obj.get("limits")?.as_object()?;
    let limits = ReportLimits {
        session: parse_report_window(raw_limits.get("session")),
        weekly: parse_report_window(raw_limits.get("weekly")),
    };
    if limits.session.is_none() && limits.weekly.is_none() {
        return None;
    }
    let mark = obj.get("mark").and_then(Value::as_str).map(str::to_owned);
    Some(Report {
        v: 2,
        at,
        limits,
        mark,
    })
}

pub fn record_reading(path: &Path, input: &Value, limits: &ReportLimits, now_ms: i64) -> bool {
    let prev = read_report(path);
    let Some(mark) = mark_of(input) else {
        return false;
    };
    let prev_mark = prev.as_ref().and_then(|p| p.mark.as_deref());
    if Some(mark.as_str()) != prev_mark {
        let at = if prev.is_some() {
            read_at(input, now_ms).unwrap_or(now_ms)
        } else {
            0
        };
        let report = Report {
            v: 2,
            at,
            limits: with_falls(limits, prev.as_ref()),
            mark: Some(mark),
        };
        if write_report(path, &report).is_err() {
            return false;
        }
        return at > 0 && now_ms.checked_sub(at).is_some_and(|age| age < FRESH_MS);
    }

    let Some(prev_report) = prev else {
        return false;
    };
    let hit = hit_cap(limits.weekly.as_ref(), prev_report.limits.weekly.as_ref())
        || hit_cap(limits.session.as_ref(), prev_report.limits.session.as_ref());
    if !hit {
        return false;
    }
    let report = Report {
        v: 2,
        at: now_ms,
        limits: with_falls(limits, Some(&prev_report)),
        mark: prev_report.mark.clone(),
    };
    write_report(path, &report).is_ok()
}

pub fn run_statusline(
    env: &Env,
    stdin: impl io::Read + Send + 'static,
    stdin_is_tty: bool,
    stdout: &mut impl io::Write,
    now_ms: i64,
) {
    run_statusline_with_timeout(env, stdin, stdin_is_tty, stdout, now_ms, INPUT_WAIT);
}

pub fn ensure_status_line(env: &Env, current_exe: &Path, force: bool) -> EnsureResult {
    ensure_status_line_for_platform(env, current_exe, force, cfg!(windows))
}

fn run_statusline_with_timeout(
    env: &Env,
    stdin: impl io::Read + Send + 'static,
    stdin_is_tty: bool,
    stdout: &mut impl io::Write,
    now_ms: i64,
    timeout: Duration,
) {
    let raw = read_bounded_stdin(stdin, stdin_is_tty, timeout);
    let input: Option<Value> = serde_json::from_slice(&raw).ok();
    let limits = input.as_ref().and_then(read_limits);
    if let (Some(ref val), Some(ref parsed_limits)) = (&input, &limits) {
        let session_id = val.get("session_id").and_then(Value::as_str);
        let path = report_path(env, &account_key(env), session_id);
        let _ = record_reading(&path, val, parsed_limits, now_ms);
    }
    let line = line_of(input.as_ref(), limits.as_ref(), now_ms);
    let _ = writeln!(stdout, "{line}");
}

fn parse_report_window(raw: Option<&Value>) -> Option<ReportLimit> {
    let obj = raw?.as_object()?;
    let percent = obj
        .get("percent")?
        .as_f64()
        .filter(|p| p.is_finite() && *p >= 0.0)?;
    let resets_at = obj
        .get("resetsAt")
        .and_then(Value::as_str)
        .filter(|s| parse_iso_ms(s).is_some())
        .map(str::to_owned);
    let fell = (obj.get("fell").and_then(Value::as_bool) == Some(true)).then_some(true);
    Some(ReportLimit {
        percent,
        resets_at,
        fell,
    })
}

fn read_limits(input: &Value) -> Option<ReportLimits> {
    let rl = input.as_object()?.get("rate_limits")?.as_object()?;
    let limits = ReportLimits {
        weekly: parse_input_window(rl.get("seven_day")),
        session: parse_input_window(rl.get("five_hour")),
    };
    if limits.weekly.is_none() && limits.session.is_none() {
        None
    } else {
        Some(limits)
    }
}

fn parse_input_window(raw: Option<&Value>) -> Option<ReportLimit> {
    let obj = raw?.as_object()?;
    let percent = obj
        .get("used_percentage")?
        .as_f64()
        .filter(|p| p.is_finite() && *p >= 0.0)?;
    let resets_at = obj
        .get("resets_at")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s > 0.0)
        .and_then(epoch_seconds_to_iso);
    Some(ReportLimit {
        percent,
        resets_at,
        fell: None,
    })
}

fn epoch_seconds_to_iso(seconds: f64) -> Option<String> {
    let ms = (seconds * 1000.0).trunc();
    if !(-MAX_JS_DATE_MS..=MAX_JS_DATE_MS).contains(&ms) {
        return None;
    }
    let epoch_ms = ms as i64;
    DateTime::from_timestamp_millis(epoch_ms)?;
    Some(format_iso_ms(epoch_ms))
}

fn with_falls(limits: &ReportLimits, prev: Option<&Report>) -> ReportLimits {
    ReportLimits {
        session: window_with_fall(
            limits.session.as_ref(),
            prev.and_then(|p| p.limits.session.as_ref()),
        ),
        weekly: window_with_fall(
            limits.weekly.as_ref(),
            prev.and_then(|p| p.limits.weekly.as_ref()),
        ),
    }
}

fn window_with_fall(cur: Option<&ReportLimit>, prev: Option<&ReportLimit>) -> Option<ReportLimit> {
    let w = cur?;
    let fell =
        prev.is_some_and(|was| was.resets_at == w.resets_at && was.percent - w.percent >= ROUNDING);
    Some(ReportLimit {
        percent: w.percent,
        resets_at: w.resets_at.clone(),
        fell: if fell { Some(true) } else { w.fell },
    })
}

fn hit_cap(cur: Option<&ReportLimit>, prev: Option<&ReportLimit>) -> bool {
    match (cur, prev) {
        (Some(w), Some(was)) => {
            w.percent >= 100.0 && was.resets_at == w.resets_at && was.percent < 100.0
        }
        _ => false,
    }
}

fn mark_of(input: &Value) -> Option<String> {
    if let Some(pc) = input
        .get("prompt_cache")
        .filter(|v| v.is_object() || v.is_array())
    {
        let requests = positive_int_field(pc, "requests")?;
        return match finite_number_str(pc.get("cache_write_tokens"), false) {
            Some(tokens) => Some(format!("r{requests}:{tokens}")),
            None => Some(format!("r{requests}")),
        };
    }
    if version_at_least(
        input.get("version").and_then(Value::as_str),
        PROMPT_CACHE_SINCE,
    ) {
        return None;
    }
    let api = input
        .get("cost")
        .and_then(|c| c.get("total_api_duration_ms"));
    finite_number_str(api, true).map(|ms| format!("a{ms}"))
}

fn positive_int_field(obj: &Value, key: &str) -> Option<i64> {
    let v = obj.get(key)?;
    json_i64(v).filter(|&n| n > 0)
}

fn json_i64(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    let f = v.as_f64().filter(|n| n.is_finite() && n.fract() == 0.0)?;
    if f >= (i64::MIN as f64) && f < (i64::MAX as f64) {
        Some(f as i64)
    } else {
        None
    }
}

fn finite_number_str(val: Option<&Value>, require_positive: bool) -> Option<String> {
    let v = val?;
    if let Some(i) = v.as_i64() {
        if require_positive && i <= 0 {
            return None;
        }
        return Some(i.to_string());
    }
    if let Some(u) = v.as_u64() {
        if require_positive && u == 0 {
            return None;
        }
        return Some(u.to_string());
    }
    let f = v.as_f64().filter(|n| n.is_finite())?;
    if require_positive && f <= 0.0 {
        return None;
    }
    if f == 0.0 {
        return Some("0".to_string());
    }
    if f.fract() == 0.0 && f >= (i64::MIN as f64) && f < (i64::MAX as f64) {
        return Some((f as i64).to_string());
    }
    Some(format!("{f}"))
}

fn read_at(input: &Value, now_ms: i64) -> Option<i64> {
    let pc = input.get("prompt_cache")?.as_object()?;
    let ttl_ms = match pc.get("ttl").and_then(Value::as_str)? {
        "5m" => 300_000i64,
        "1h" => 3_600_000i64,
        _ => return None,
    };
    let expires_at = pc
        .get("expires_at")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let sent_ms = ((expires_at * 1000.0).round() as i64).saturating_sub(ttl_ms);
    Some(now_ms.min(sent_ms))
}

fn version_at_least(version: Option<&str>, min: (u64, u64, u64)) -> bool {
    let Some(ver) = version else {
        return false;
    };
    let mut parts = ver.splitn(3, '.');
    let (Some(a_str), Some(b_str), Some(c_rest)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if a_str.is_empty()
        || !a_str.bytes().all(|b| b.is_ascii_digit())
        || b_str.is_empty()
        || !b_str.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let c_len = c_rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if c_len == 0 {
        return false;
    }
    let (Ok(a), Ok(b), Ok(c)) = (
        a_str.parse::<u64>(),
        b_str.parse::<u64>(),
        c_rest[..c_len].parse::<u64>(),
    ) else {
        return false;
    };
    (a, b, c) >= min
}

fn write_report(path: &Path, report: &Report) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(report)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    fs::write(path, &bytes)
}

enum InputChunk {
    Data(Vec<u8>),
    Overflow,
    Done,
}

fn read_bounded_stdin(
    mut stdin: impl io::Read + Send + 'static,
    stdin_is_tty: bool,
    timeout: Duration,
) -> Vec<u8> {
    if stdin_is_tty {
        return Vec::new();
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut total = 0usize;
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(InputChunk::Done);
                    break;
                }
                Ok(n) => {
                    total = total.saturating_add(n);
                    if total > MAX_INPUT_BYTES {
                        let _ = tx.send(InputChunk::Overflow);
                        break;
                    }
                    if tx.send(InputChunk::Data(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = tx.send(InputChunk::Done);
                    break;
                }
            }
        }
    });

    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(InputChunk::Data(chunk)) => {
                out.extend_from_slice(&chunk);
                if out.len() > MAX_INPUT_BYTES {
                    out.clear();
                    break;
                }
            }
            Ok(InputChunk::Overflow) => {
                out.clear();
                break;
            }
            Ok(InputChunk::Done)
            | Err(mpsc::RecvTimeoutError::Timeout)
            | Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    out
}

fn line_of(input: Option<&Value>, limits: Option<&ReportLimits>, now_ms: i64) -> String {
    let mut parts = Vec::new();
    if let Some(model) = input
        .and_then(|v| v.get("model"))
        .and_then(|m| m.get("display_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(strip_control_chars(model));
    }
    if let Some(week) = limits.and_then(|l| l.weekly.as_ref()) {
        let pct = week.percent.floor() as i64;
        match time_left(week.resets_at.as_deref(), now_ms) {
            Some(left) => parts.push(format!("week {pct}% · {left} left")),
            None => parts.push(format!("week {pct}%")),
        }
    }
    parts.join(" · ")
}

fn strip_control_chars(s: &str) -> String {
    s.chars()
        .filter(|&ch| !(ch <= '\x1f' || ch == '\x7f'))
        .collect()
}

fn time_left(iso: Option<&str>, now_ms: i64) -> Option<String> {
    let reset_ms = parse_iso_ms(iso?)?;
    let diff_sec = (((reset_ms - now_ms) as f64 / 1000.0) + 0.5).floor() as i64;
    if diff_sec <= 0 {
        return None;
    }
    let d = diff_sec / 86_400;
    let h = (diff_sec % 86_400) / 3_600;
    let m = (diff_sec % 3_600) / 60;
    if d > 0 {
        Some(format!("{d}d {h}h"))
    } else if h > 0 {
        Some(format!("{h}h {m}m"))
    } else {
        Some(format!("{m}m"))
    }
}

fn ensure_status_line_for_platform(
    env: &Env,
    current_exe: &Path,
    force: bool,
    is_windows: bool,
) -> EnsureResult {
    if is_disabled(env.ccquota_statusline.as_deref()) {
        return EnsureResult::only(StatusLineOutcome::Off);
    }
    if is_windows {
        return EnsureResult::only(StatusLineOutcome::Unsupported);
    }
    let dir = claude_dir(env);
    if !fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return EnsureResult::only(StatusLineOutcome::NoClaude);
    }

    let file = match resolve_settings_target(&dir) {
        Ok(path) => path,
        Err(code) => return EnsureResult::failed(code),
    };

    let LoadedSettings {
        before,
        mut settings,
    } = match load_settings(&file) {
        Ok(loaded) => loaded,
        Err(result) => return result,
    };

    let want = our_command(env, current_exe);
    let hooks_off = settings.get("disableAllHooks").and_then(Value::as_bool) == Some(true);

    if let Some(have) = settings.get("statusLine").cloned() {
        if !is_ours(&have) {
            let outcome = if feeds_ours(&have) {
                StatusLineOutcome::Feeds
            } else {
                StatusLineOutcome::Theirs
            };
            return EnsureResult::only(outcome);
        }
        let already_matches = have.get("command").and_then(Value::as_str) == Some(want.as_str());
        if !already_matches {
            let mut updated_have = have.as_object().cloned().unwrap_or_default();
            updated_have.insert("command".to_string(), Value::String(want));
            settings.insert("statusLine".to_string(), Value::Object(updated_have));
            if let Some(err_result) = apply_settings_write(&file, before.as_deref(), &settings) {
                return err_result;
            }
        }
        remember_installed(env, &file);
        let outcome = if already_matches {
            StatusLineOutcome::Present
        } else {
            StatusLineOutcome::Updated
        };
        return EnsureResult::with_hooks(outcome, hooks_off);
    }

    if !force && installed_before(env, &file) {
        return EnsureResult::only(StatusLineOutcome::Removed);
    }

    let mut sl = Map::new();
    sl.insert("type".to_string(), Value::String("command".to_string()));
    sl.insert("command".to_string(), Value::String(want));
    settings.insert("statusLine".to_string(), Value::Object(sl));
    if let Some(err_result) = apply_settings_write(&file, before.as_deref(), &settings) {
        return err_result;
    }
    remember_installed(env, &file);
    EnsureResult::with_hooks(StatusLineOutcome::Installed, hooks_off)
}

fn is_disabled(flag: Option<&str>) -> bool {
    flag.is_some_and(|s| {
        s.eq_ignore_ascii_case("0")
            || s.eq_ignore_ascii_case("off")
            || s.eq_ignore_ascii_case("no")
            || s.eq_ignore_ascii_case("false")
    })
}

fn resolve_settings_target(dir: &Path) -> Result<PathBuf, String> {
    let link = dir.join("settings.json");
    if let Ok(real) = fs::canonicalize(&link) {
        return Ok(real);
    }
    if fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("a dangling symlink".to_string());
    }
    Ok(fs::canonicalize(dir)
        .map(|d| d.join("settings.json"))
        .unwrap_or(link))
}

struct LoadedSettings {
    before: Option<Vec<u8>>,
    settings: Map<String, Value>,
}

fn load_settings(file: &Path) -> Result<LoadedSettings, EnsureResult> {
    let bytes = match fs::read(file) {
        Ok(b) => Some(b),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(EnsureResult::failed(io_error_code(&err))),
    };
    let Some(ref raw_bytes) = bytes else {
        return Ok(LoadedSettings {
            before: None,
            settings: Map::new(),
        });
    };
    let Ok(text) = std::str::from_utf8(raw_bytes) else {
        return Err(EnsureResult::only(StatusLineOutcome::Invalid));
    };
    if text.trim().is_empty() {
        return Ok(LoadedSettings {
            before: bytes,
            settings: Map::new(),
        });
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(settings)) => Ok(LoadedSettings {
            before: bytes,
            settings,
        }),
        _ => Err(EnsureResult::only(StatusLineOutcome::Invalid)),
    }
}

fn apply_settings_write(
    file: &Path,
    before: Option<&[u8]>,
    settings: &Map<String, Value>,
) -> Option<EnsureResult> {
    match write_settings(file, before, settings) {
        WriteOutcome::Written => None,
        WriteOutcome::Changed => Some(EnsureResult::only(StatusLineOutcome::Busy)),
        WriteOutcome::Failed(code) => Some(EnsureResult::failed(code)),
    }
}

fn our_command(env: &Env, current_exe: &Path) -> String {
    let cache_root = xdg_cache_root(env);
    let exe = stable_exe(env, current_exe);
    format!(
        "XDG_CACHE_HOME={} {} statusline",
        shell_quote(&cache_root.to_string_lossy()),
        shell_quote(&exe.to_string_lossy()),
    )
}

fn xdg_cache_root(env: &Env) -> PathBuf {
    let dir = cache_dir(env);
    let parent = dir.parent().unwrap_or(dir.as_path());
    lexical_resolve(&env.cwd, parent)
}

fn stable_exe(env: &Env, current_exe: &Path) -> PathBuf {
    stable_exe_with(
        env,
        current_exe,
        |p| fs::canonicalize(p).ok(),
        |p| p.exists(),
    )
}

fn stable_exe_with(
    env: &Env,
    current_exe: &Path,
    realpath: impl Fn(&Path) -> Option<PathBuf>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let Some(real_self) = realpath(current_exe) else {
        return current_exe.to_path_buf();
    };
    let self_str = real_self.to_string_lossy();
    if !is_fleeting_path(&self_str) {
        return current_exe.to_path_buf();
    }
    if let Some(launcher) = snap_launcher(&self_str) {
        if exists(&launcher) {
            return launcher;
        }
    }

    let exe_name = real_self
        .file_name()
        .or_else(|| current_exe.file_name())
        .unwrap_or_else(|| OsStr::new("ccquota"));

    let mut candidates = Vec::new();
    if let Some(ref argv0) = env.argv0 {
        if argv0.is_absolute() {
            candidates.push(argv0.clone());
        }
    }
    if let Some(ref path_var) = env.path_var {
        for dir in std::env::split_paths(path_var) {
            if !dir.as_os_str().is_empty() && dir.is_absolute() {
                candidates.push(dir.join(exe_name));
            }
        }
    }
    if let Some(opt_bin) = homebrew_opt_bin(&self_str) {
        candidates.push(opt_bin);
    }

    for candidate in candidates {
        if is_fleeting_path(&candidate.to_string_lossy()) {
            continue;
        }
        if realpath(&candidate).as_deref() == Some(real_self.as_path()) {
            return candidate;
        }
    }
    current_exe.to_path_buf()
}

fn is_fleeting_path(path: &str) -> bool {
    path.contains("/Cellar/")
        || path.starts_with("/nix/store/")
        || path.starts_with("/gnu/store/")
        || snap_package_of_rev(path).is_some()
}

fn snap_package_of_rev(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/snap/")?;
    let (pkg, after_pkg) = rest.split_once('/')?;
    let (rev, _after_rev) = after_pkg.split_once('/')?;
    if pkg.is_empty() || rev.is_empty() {
        None
    } else {
        Some(pkg)
    }
}

fn snap_launcher(path: &str) -> Option<PathBuf> {
    let pkg = snap_package_of_rev(path)?;
    Some(PathBuf::from(format!("/snap/bin/{pkg}")))
}

fn homebrew_opt_bin(path: &str) -> Option<PathBuf> {
    let (prefix, rest) = path.rsplit_once("/Cellar/")?;
    let mut parts = rest.split('/');
    let formula = parts.next().filter(|s| !s.is_empty())?;
    let _version = parts.next().filter(|s| !s.is_empty())?;
    if parts.next() != Some("bin") {
        return None;
    }
    let bin_name = parts.next().filter(|s| !s.is_empty())?;
    if parts.next().is_some() {
        return None;
    }
    Some(PathBuf::from(format!(
        "{prefix}/opt/{formula}/bin/{bin_name}"
    )))
}

fn is_ours(status_line: &Value) -> bool {
    let Some(cmd) = status_line
        .as_object()
        .and_then(|o| o.get("command"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let Some(words) = shell_words(cmd) else {
        return false;
    };
    let mut slice = words.as_slice();
    if slice
        .first()
        .and_then(|w| w.strip_prefix("XDG_CACHE_HOME="))
        .is_some_and(|val| !val.is_empty())
    {
        slice = &slice[1..];
    }
    match slice {
        [a, b, c] => is_node_word(a) && is_legacy_script_word(b) && c == "statusline",
        [a, b] => is_native_bin_word(a) && b == "statusline",
        _ => false,
    }
}

fn is_node_word(word: &str) -> bool {
    let base = word.rsplit(['/', '\\']).next().unwrap_or("");
    !base.is_empty() && base.to_ascii_lowercase().contains("node")
}

fn is_legacy_script_word(word: &str) -> bool {
    let mut rev = word.rsplit(['/', '\\']);
    let Some(script) = rev.next() else {
        return false;
    };
    let Some(dir) = rev.next() else {
        return false;
    };
    dir.eq_ignore_ascii_case("bin") && script.eq_ignore_ascii_case("ccquota.js")
}

fn is_native_bin_word(word: &str) -> bool {
    let base = word.rsplit(['/', '\\']).next().unwrap_or("");
    base.eq_ignore_ascii_case("ccquota")
        || base.eq_ignore_ascii_case("ccquota.cmd")
        || base.eq_ignore_ascii_case("ccquota.exe")
}

fn feeds_ours(status_line: &Value) -> bool {
    let Some(cmd) = status_line
        .as_object()
        .and_then(|o| o.get("command"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let re = FEEDS_OURS_RE.get_or_init(|| {
        Regex::new(
            r#"(?:^|[^A-Za-z0-9_.-])ccquota(?:\.js|\.cmd|\.exe)?['"]?\s+statusline(?:$|[^A-Za-z0-9_])"#,
        )
        .expect("valid feeds_ours regex")
    });
    re.is_match(cmd)
}

fn shell_words(command: &str) -> Option<Vec<String>> {
    let bytes = command.as_bytes();
    let mut words = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b' ' || bytes[i] == b'\t' {
            i += 1;
            continue;
        }
        let mut word = String::new();
        while i < bytes.len() && bytes[i] != b' ' && bytes[i] != b'\t' {
            match bytes[i] {
                b'\'' => {
                    let rel_end = command[i + 1..].find('\'')?;
                    word.push_str(&command[i + 1..i + 1 + rel_end]);
                    i += rel_end + 2;
                }
                b'\\' if bytes.get(i + 1) == Some(&b'\'') => {
                    word.push('\'');
                    i += 2;
                }
                ch if is_shell_word_byte(ch) => {
                    word.push(ch as char);
                    i += 1;
                }
                _ => return None,
            }
        }
        words.push(word);
    }
    Some(words)
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(is_safe_unquoted_byte) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn is_safe_unquoted_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
        )
}

fn is_shell_word_byte(b: u8) -> bool {
    is_safe_unquoted_byte(b) || b == b'~'
}

#[derive(Debug, PartialEq, Eq)]
enum WriteOutcome {
    Written,
    Changed,
    Failed(String),
}

fn write_settings(
    file: &Path,
    before: Option<&[u8]>,
    settings: &Map<String, Value>,
) -> WriteOutcome {
    write_settings_hooked(file, before, settings, || {})
}

fn write_settings_hooked(
    file: &Path,
    before: Option<&[u8]>,
    settings: &Map<String, Value>,
    before_cas: impl FnOnce(),
) -> WriteOutcome {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = file.as_os_str().to_os_string();
    tmp_os.push(format!(".ccquota-{}-{seq}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_os);

    let step = (|| -> io::Result<WriteOutcome> {
        if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let mode = existing_file_mode(file);
        let mut rendered = serde_json::to_string_pretty(&Value::Object(settings.clone()))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        rendered.push('\n');

        {
            let mut fh = open_temp_file(&tmp, mode)?;
            fh.write_all(rendered.as_bytes())?;
            sync_settings_file(&fh)?;
        }
        apply_file_mode(&tmp, mode)?;

        before_cas();

        let now = match fs::read(file) {
            Ok(b) => Some(b),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(_) => None,
        };
        if now.as_deref() != before {
            let _ = fs::remove_file(&tmp);
            return Ok(WriteOutcome::Changed);
        }
        fs::rename(&tmp, file)?;
        Ok(WriteOutcome::Written)
    })();

    match step {
        Ok(outcome) => outcome,
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            WriteOutcome::Failed(io_error_code(&err))
        }
    }
}

#[cfg(unix)]
fn existing_file_mode(file: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(file)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o644)
}

#[cfg(not(unix))]
fn existing_file_mode(_file: &Path) -> u32 {
    0o644
}

#[cfg(unix)]
fn open_temp_file(tmp: &Path, mode: u32) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(tmp)
}

#[cfg(not(unix))]
fn open_temp_file(tmp: &Path, _mode: u32) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(tmp)
}

#[cfg(unix)]
fn apply_file_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn apply_file_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

fn sync_settings_file(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(err) if is_ignorable_fsync_error(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn is_ignorable_fsync_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EINVAL | libc::ENOTSUP | libc::EPERM | libc::ENOSYS)
    )
}

#[cfg(not(unix))]
fn is_ignorable_fsync_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
    )
}

#[cfg(unix)]
fn io_error_code(err: &io::Error) -> String {
    match err.raw_os_error() {
        Some(libc::EACCES) => "EACCES".to_string(),
        Some(libc::EPERM) => "EPERM".to_string(),
        Some(libc::ENOENT) => "ENOENT".to_string(),
        Some(libc::EEXIST) => "EEXIST".to_string(),
        Some(libc::EISDIR) => "EISDIR".to_string(),
        Some(libc::ENOTDIR) => "ENOTDIR".to_string(),
        Some(libc::EROFS) => "EROFS".to_string(),
        Some(libc::ENOSPC) => "ENOSPC".to_string(),
        Some(libc::ELOOP) => "ELOOP".to_string(),
        Some(libc::EBUSY) => "EBUSY".to_string(),
        Some(libc::EIO) => "EIO".to_string(),
        Some(libc::EINVAL) => "EINVAL".to_string(),
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG".to_string(),
        _ => fallback_error_code(err),
    }
}

#[cfg(not(unix))]
fn io_error_code(err: &io::Error) -> String {
    fallback_error_code(err)
}

fn fallback_error_code(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::PermissionDenied => "EACCES".to_string(),
        io::ErrorKind::NotFound => "ENOENT".to_string(),
        io::ErrorKind::AlreadyExists => "EEXIST".to_string(),
        _ => "an unknown error".to_string(),
    }
}

fn installed_before(env: &Env, file: &Path) -> bool {
    let target = file.to_string_lossy();
    let state_mark = state_dir(env).join(MARK_FILENAME);
    let legacy_cache_mark = cache_dir(env).join(MARK_FILENAME);
    [state_mark, legacy_cache_mark]
        .into_iter()
        .any(|mark| marker_contains(&mark, &target))
}

fn marker_contains(mark: &Path, target: &str) -> bool {
    let Ok(bytes) = fs::read(mark) else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    val.get("files")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some(target)))
}

fn remember_installed(env: &Env, file: &Path) {
    let target = file.to_string_lossy().into_owned();
    let dir = state_dir(env);
    let mark = dir.join(MARK_FILENAME);
    let mut files = fs::read(&mark)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("files").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    if files
        .iter()
        .any(|item| item.as_str() == Some(target.as_str()))
    {
        return;
    }
    files.push(Value::String(target));
    if fs::create_dir_all(&dir).is_ok() {
        if let Ok(bytes) = serde_json::to_vec(&serde_json::json!({ "files": files })) {
            let _ = fs::write(&mark, bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::ffi::OsString;

    #[test]
    fn shell_quote_and_words_roundtrip_special_paths_and_reject_operators() {
        for sample in [
            "/usr/local/bin/ccquota",
            "/Users/alice/My Apps/ccquota",
            "/Users/o'hara/.cache",
            "a'b'c",
        ] {
            let quoted = shell_quote(sample);
            assert_eq!(shell_words(&quoted), Some(vec![sample.to_string()]));
        }
        assert_eq!(
            shell_words("XDG_CACHE_HOME='~/.cache' '/opt/my dir/ccquota' statusline"),
            Some(vec![
                "XDG_CACHE_HOME=~/.cache".to_string(),
                "/opt/my dir/ccquota".to_string(),
                "statusline".to_string(),
            ])
        );
        assert_eq!(shell_words("ccquota statusline | cat"), None);
        assert_eq!(shell_words("ccquota statusline; echo hi"), None);
        assert_eq!(shell_words("\"ccquota\" statusline"), None);
        assert_eq!(shell_words("'unclosed"), None);
    }

    #[test]
    fn is_ours_and_feeds_ours_recognize_legacy_node_and_native_commands() {
        for ours in [
            "XDG_CACHE_HOME=/Users/a/.cache /opt/homebrew/bin/node /Users/a/ccmonitor/bin/ccquota.js statusline",
            "nodejs 'C:\\app\\bin\\ccquota.js' statusline",
            "/usr/bin/node22 'bin/ccquota.js' statusline",
            "XDG_CACHE_HOME='/Users/a b/.cache' '/Users/a b/.cargo/bin/ccquota' statusline",
            "ccquota statusline",
            "'C:\\Tools\\ccquota.exe' statusline",
            "ccquota.cmd statusline",
        ] {
            assert!(is_ours(&json!({ "type": "command", "command": ours })), "{ours}");
        }

        for not_ours in [
            "bun /Users/a/ccmonitor/bin/ccquota.js statusline",
            "nodejs C:\\app\\bin\\ccquota.js statusline",
            ": ccquota statusline",
            "echo ccquota statusline",
            "ccquota statusline --extra",
            "input=$(cat); printf '%s' \"$input\" | ccquota statusline >/dev/null; my-line",
            "~/.claude/my-statusline.sh",
        ] {
            assert!(
                !is_ours(&json!({ "type": "command", "command": not_ours })),
                "{not_ours}"
            );
        }

        for feeds in [
            "input=$(cat); printf '%s' \"$input\" | XDG_CACHE_HOME=~/.cache node /path/to/bin/ccquota.js statusline >/dev/null; ~/.claude/my.sh",
            "tee >('/opt/my dir/ccquota' statusline >/dev/null) | ~/.claude/my.sh",
            "\"C:\\bin\\ccquota.exe\" statusline | custom",
            "ccquota.cmd statusline | custom",
        ] {
            assert!(feeds_ours(&json!({ "command": feeds })), "{feeds}");
        }

        for not_feeds in [
            "~/.claude/my-statusline.sh",
            "my-ccquota statusline",
            "other_ccquota statusline",
            "foo.ccquota statusline",
        ] {
            assert!(!feeds_ours(&json!({ "command": not_feeds })), "{not_feeds}");
        }
    }

    #[test]
    fn stable_exe_resolves_cellar_nix_guix_snap_and_preserves_stable_paths() {
        let mut links: HashMap<PathBuf, PathBuf> = HashMap::new();
        let cellar = PathBuf::from("/opt/homebrew/Cellar/ccquota/0.1.0/bin/ccquota");
        let opt = PathBuf::from("/opt/homebrew/opt/ccquota/bin/ccquota");
        let brew_bin = PathBuf::from("/opt/homebrew/bin/ccquota");
        links.insert(cellar.clone(), cellar.clone());
        links.insert(opt.clone(), cellar.clone());
        links.insert(brew_bin.clone(), cellar.clone());

        let env_with_path = Env {
            path_var: Some(OsString::from("/usr/bin:/opt/homebrew/bin")),
            ..Env::default()
        };
        assert_eq!(
            stable_exe_with(
                &env_with_path,
                &cellar,
                |p| links.get(p).cloned(),
                |_| false
            ),
            brew_bin
        );

        let env_no_path = Env::default();
        assert_eq!(
            stable_exe_with(&env_no_path, &cellar, |p| links.get(p).cloned(), |_| false),
            opt
        );

        let nix_store = PathBuf::from("/nix/store/abc123-ccquota-0.1.0/bin/ccquota");
        let nix_profile = PathBuf::from("/Users/alice/.nix-profile/bin/ccquota");
        links.insert(nix_store.clone(), nix_store.clone());
        links.insert(nix_profile.clone(), nix_store.clone());
        let env_nix = Env {
            argv0: Some(nix_profile.clone()),
            ..Env::default()
        };
        assert_eq!(
            stable_exe_with(&env_nix, &nix_store, |p| links.get(p).cloned(), |_| false),
            nix_profile
        );

        let guix_store = PathBuf::from("/gnu/store/xyz987-ccquota/bin/ccquota");
        let guix_profile = PathBuf::from("/home/alice/.guix-profile/bin/ccquota");
        links.insert(guix_store.clone(), guix_store.clone());
        links.insert(guix_profile.clone(), guix_store.clone());
        let env_guix = Env {
            path_var: Some(OsString::from("/home/alice/.guix-profile/bin")),
            ..Env::default()
        };
        assert_eq!(
            stable_exe_with(&env_guix, &guix_store, |p| links.get(p).cloned(), |_| false),
            guix_profile
        );

        let snap_rev = PathBuf::from("/snap/ccquota/42/bin/ccquota");
        links.insert(snap_rev.clone(), snap_rev.clone());
        assert_eq!(
            stable_exe_with(
                &Env::default(),
                &snap_rev,
                |p| links.get(p).cloned(),
                |p| p == Path::new("/snap/bin/ccquota"),
            ),
            PathBuf::from("/snap/bin/ccquota")
        );

        let cargo_bin = PathBuf::from("/Users/alice/.cargo/bin/ccquota");
        let shell_alias_bin = PathBuf::from("/tmp/ephemeral-bin/ccquota");
        links.insert(cargo_bin.clone(), cargo_bin.clone());
        links.insert(shell_alias_bin.clone(), cargo_bin.clone());
        let env_stable = Env {
            path_var: Some(OsString::from("/tmp/ephemeral-bin")),
            ..Env::default()
        };
        assert_eq!(
            stable_exe_with(
                &env_stable,
                &cargo_bin,
                |p| links.get(p).cloned(),
                |_| false
            ),
            cargo_bin
        );
    }

    #[test]
    fn mark_of_formats_integers_without_decimal_suffix_and_respects_version_cutoff() {
        assert_eq!(
            mark_of(&json!({ "prompt_cache": { "requests": 12.0, "cache_write_tokens": 340.0 } })),
            Some("r12:340".to_string())
        );
        assert_eq!(
            mark_of(&json!({ "prompt_cache": { "requests": 7 } })),
            Some("r7".to_string())
        );
        assert_eq!(
            mark_of(&json!({ "prompt_cache": { "requests": 0, "cache_write_tokens": 100 } })),
            None
        );
        assert_eq!(
            mark_of(&json!({ "version": "2.1.250", "cost": { "total_api_duration_ms": 850.0 } })),
            Some("a850".to_string())
        );
        assert_eq!(
            mark_of(&json!({ "version": "2.1.251", "cost": { "total_api_duration_ms": 850 } })),
            None
        );
        assert_eq!(
            mark_of(
                &json!({ "version": "2.1.251-beta.1", "cost": { "total_api_duration_ms": 850 } })
            ),
            None
        );
    }

    #[test]
    fn write_settings_steps_back_when_file_changes_mid_flight_and_cleans_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("settings.json");
        let initial = b"{\"theme\":\"dark\"}\n";
        fs::write(&file, initial).unwrap();

        let mut next = Map::new();
        next.insert("theme".to_string(), Value::String("dark".to_string()));
        next.insert(
            "statusLine".to_string(),
            json!({ "type": "command", "command": "ccquota statusline" }),
        );

        let outcome = write_settings_hooked(&file, Some(initial), &next, || {
            fs::write(&file, "{\"theme\":\"light\"}\n").unwrap();
        });
        assert_eq!(outcome, WriteOutcome::Changed);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "{\"theme\":\"light\"}\n"
        );
        let entries: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["settings.json".to_string()]);
    }

    #[test]
    fn ensure_status_line_returns_unsupported_on_windows_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env {
            home: tmp.path().to_path_buf(),
            ..Env::default()
        };
        let res = ensure_status_line_for_platform(&env, Path::new("/bin/ccquota"), false, true);
        assert_eq!(res, EnsureResult::only(StatusLineOutcome::Unsupported));
    }

    #[test]
    fn stdin_timeout_stops_promptly_and_keeps_partial_bytes() {
        let (reader_pipe, mut writer_pipe) = os_pipe_pair();
        writer_pipe
            .write_all(br#"{"model":{"display_name":"Sonnet 4.6"}}"#)
            .unwrap();
        writer_pipe.flush().unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let env = Env {
            home: tmp.path().to_path_buf(),
            ..Env::default()
        };
        let mut out = Vec::new();
        let started = Instant::now();
        run_statusline_with_timeout(
            &env,
            reader_pipe,
            false,
            &mut out,
            1_700_000_000_000,
            Duration::from_millis(80),
        );
        assert!(started.elapsed() < Duration::from_millis(600));
        assert_eq!(String::from_utf8(out).unwrap(), "Sonnet 4.6\n");
        drop(writer_pipe);
    }

    fn os_pipe_pair() -> (File, File) {
        #[cfg(unix)]
        {
            use std::os::unix::io::FromRawFd;
            let mut fds = [0i32; 2];
            let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
            assert_eq!(rc, 0);
            unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
        }
        #[cfg(not(unix))]
        {
            panic!("unix pipe helper");
        }
    }
}
