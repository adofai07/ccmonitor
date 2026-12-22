use std::io;
use std::path::{Path, PathBuf};

use crate::paths::Env;
use crate::types::{Report, ReportLimits};

pub const FRESH_MS: i64 = 300_000;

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

pub fn report_prefix(account: &str) -> String {
    let _ = account;
    unimplemented!()
}

pub fn report_path(env: &Env, account: &str, session_id: Option<&str>) -> PathBuf {
    let _ = (env, account, session_id);
    unimplemented!()
}

pub fn read_report(path: &Path) -> Option<Report> {
    let _ = path;
    unimplemented!()
}

pub fn record_reading(
    path: &Path,
    input: &serde_json::Value,
    limits: &ReportLimits,
    now_ms: i64,
) -> bool {
    let _ = (path, input, limits, now_ms);
    unimplemented!()
}

pub fn run_statusline(
    env: &Env,
    stdin: impl io::Read + Send + 'static,
    stdin_is_tty: bool,
    stdout: &mut impl io::Write,
    now_ms: i64,
) {
    let _ = (env, stdin, stdin_is_tty, stdout, now_ms);
    unimplemented!()
}

pub fn ensure_status_line(env: &Env, current_exe: &Path, force: bool) -> EnsureResult {
    let _ = (env, current_exe, force);
    unimplemented!()
}
