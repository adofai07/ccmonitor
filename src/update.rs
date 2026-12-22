use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::paths::sha256_prefix;

pub const FETCH_MS: u64 = 120_000;
pub const CHECK_MS: u64 = 30_000;

const DEFAULT_GIT_TIMEOUT_MS: u64 = 15_000;
const NETWORK_GIT_TIMEOUT_MS: u64 = 60_000;
const SERVER_PATHS: [&str; 3] = ["Cargo.toml", "Cargo.lock", "src"];
const PAGE_PATH: &str = "public";
const MANIFEST_PATH: &str = "public/weather/manifest.json";
const STDOUT_CAP: usize = 1 << 20;
const STDERR_CAP: usize = 1 << 14;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitVersion {
    pub page: Option<String>,
    pub server: String,
    pub manifest: Option<String>,
}

pub struct UpdateConfig {
    pub root: PathBuf,
    pub fetch_ms: u64,
    pub check_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FastForwardOutcome {
    Moved {
        from: String,
        to: String,
        count: u64,
        upstream: String,
    },
    Detached,
    NoCommit,
    NoUpstream {
        branch: String,
    },
    Current {
        upstream: String,
    },
    Ahead {
        upstream: String,
    },
    Diverged {
        upstream: String,
    },
    Dirty {
        upstream: String,
        count: u64,
    },
    Failed {
        upstream: String,
        count: u64,
        detail: String,
    },
}

#[derive(Debug)]
struct GitOutput {
    ok: bool,
    out: String,
    why: String,
}

pub struct UpdateHandle {
    pub upstream: Option<String>,
    version: Arc<Mutex<Option<GitVersion>>>,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl UpdateHandle {
    pub fn version(&self) -> Option<GitVersion> {
        self.version.lock().unwrap().clone()
    }

    pub async fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

pub async fn version_of(root: &Path) -> Option<GitVersion> {
    version_of_cancellable(root, None).await
}

async fn version_of_cancellable(
    root: &Path,
    shutdown: Option<&watch::Receiver<bool>>,
) -> Option<GitVersion> {
    // Separate ls-tree calls because passing public/weather/manifest.json alongside public expands public/.
    let (top, manifest) = tokio::join!(
        run_git(
            root,
            &[
                "ls-tree",
                "HEAD",
                "--",
                SERVER_PATHS[0],
                SERVER_PATHS[1],
                SERVER_PATHS[2],
                PAGE_PATH,
            ],
            DEFAULT_GIT_TIMEOUT_MS,
            shutdown.cloned(),
        ),
        run_git(
            root,
            &["ls-tree", "HEAD", "--", MANIFEST_PATH],
            DEFAULT_GIT_TIMEOUT_MS,
            shutdown.cloned(),
        ),
    );
    if !top.ok || !manifest.ok {
        return None;
    }

    let mut ids = HashMap::new();
    for line in top.out.lines().chain(manifest.out.lines()) {
        if let Some((path, oid)) = parse_ls_tree_line(line) {
            ids.insert(path.to_string(), oid.to_string());
        }
    }

    let server_input = SERVER_PATHS
        .iter()
        .map(|p| format!("{p} {}", ids.get(*p).map_or("-", String::as_str)))
        .collect::<Vec<_>>()
        .join("\n");

    Some(GitVersion {
        page: ids.remove(PAGE_PATH),
        server: sha256_prefix(&server_input, 16),
        manifest: ids.remove(MANIFEST_PATH),
    })
}

fn parse_ls_tree_line(line: &str) -> Option<(&str, &str)> {
    let (meta, path) = line.split_once('\t')?;
    let mut parts = meta.split_whitespace();
    let _mode = parts.next()?;
    let _kind = parts.next()?;
    let oid = parts.next()?;
    if parts.next().is_some() || oid.is_empty() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((path, oid))
}

pub async fn fast_forward(root: &Path) -> FastForwardOutcome {
    fast_forward_cancellable(root, None).await
}

async fn fast_forward_cancellable(
    root: &Path,
    shutdown: Option<&watch::Receiver<bool>>,
) -> FastForwardOutcome {
    let branch = run_git(
        root,
        &["symbolic-ref", "-q", "--short", "HEAD"],
        DEFAULT_GIT_TIMEOUT_MS,
        shutdown.cloned(),
    )
    .await;
    if !branch.ok {
        return FastForwardOutcome::Detached;
    }

    let (head, up, name) = tokio::join!(
        run_git(
            root,
            &["rev-parse", "--verify", "-q", "HEAD"],
            DEFAULT_GIT_TIMEOUT_MS,
            shutdown.cloned(),
        ),
        run_git(
            root,
            &["rev-parse", "--verify", "-q", "@{upstream}"],
            DEFAULT_GIT_TIMEOUT_MS,
            shutdown.cloned(),
        ),
        run_git(
            root,
            &["rev-parse", "--abbrev-ref", "@{upstream}"],
            DEFAULT_GIT_TIMEOUT_MS,
            shutdown.cloned(),
        ),
    );

    if !head.ok {
        return FastForwardOutcome::NoCommit;
    }
    if !up.ok {
        return FastForwardOutcome::NoUpstream { branch: branch.out };
    }
    let upstream = if name.ok && !name.out.is_empty() {
        name.out
    } else {
        "the upstream".to_string()
    };
    if head.out == up.out {
        return FastForwardOutcome::Current { upstream };
    }

    let is_behind = run_git(
        root,
        &["merge-base", "--is-ancestor", &head.out, &up.out],
        DEFAULT_GIT_TIMEOUT_MS,
        shutdown.cloned(),
    )
    .await;
    if !is_behind.ok {
        let is_ahead = run_git(
            root,
            &["merge-base", "--is-ancestor", &up.out, &head.out],
            DEFAULT_GIT_TIMEOUT_MS,
            shutdown.cloned(),
        )
        .await;
        return if is_ahead.ok {
            FastForwardOutcome::Ahead { upstream }
        } else {
            FastForwardOutcome::Diverged { upstream }
        };
    }

    let range = format!("{}..{}", head.out, up.out);
    let count_out = run_git(
        root,
        &["rev-list", "--count", &range],
        DEFAULT_GIT_TIMEOUT_MS,
        shutdown.cloned(),
    )
    .await;
    let count = count_out.out.parse::<u64>().unwrap_or(0);

    let status = run_git(
        root,
        &["status", "--porcelain", "--untracked-files=no"],
        DEFAULT_GIT_TIMEOUT_MS,
        shutdown.cloned(),
    )
    .await;
    if !status.ok {
        return FastForwardOutcome::Failed {
            upstream,
            count,
            detail: status.why,
        };
    }
    if !status.out.is_empty() {
        return FastForwardOutcome::Dirty { upstream, count };
    }

    // Merge the verified commit OID rather than @{upstream} so a concurrent fetch cannot move the target.
    let merged = run_git(
        root,
        &["merge", "--ff-only", "--quiet", &up.out],
        NETWORK_GIT_TIMEOUT_MS,
        shutdown.cloned(),
    )
    .await;
    if !merged.ok {
        return FastForwardOutcome::Failed {
            upstream,
            count,
            detail: merged.why,
        };
    }

    FastForwardOutcome::Moved {
        from: head.out,
        to: up.out,
        count,
        upstream,
    }
}

fn describe_outcome(outcome: &FastForwardOutcome) -> Option<String> {
    match outcome {
        FastForwardOutcome::Moved {
            from,
            to,
            count,
            upstream,
        } => {
            let from_short = &from[..7.min(from.len())];
            let to_short = &to[..7.min(to.len())];
            Some(format!(
                "pulled {} from {upstream} ({from_short}..{to_short})",
                commits_phrase(*count)
            ))
        }
        FastForwardOutcome::Dirty { upstream, count } => Some(format!(
            "{upstream} has {}; not pulled while this checkout has uncommitted changes",
            commits_phrase(*count)
        )),
        FastForwardOutcome::Diverged { upstream } => {
            Some(format!("this branch and {upstream} have diverged; not pulled"))
        }
        FastForwardOutcome::Failed {
            upstream, detail, ..
        } => Some(format!("could not pull {upstream}: {detail}")),
        FastForwardOutcome::Detached
        | FastForwardOutcome::NoCommit
        | FastForwardOutcome::NoUpstream { .. }
        | FastForwardOutcome::Current { .. }
        | FastForwardOutcome::Ahead { .. } => None,
    }
}

fn commits_phrase(n: u64) -> String {
    format!("{n} new commit{}", if n == 1 { "" } else { "s" })
}

pub async fn follow<F>(
    cfg: UpdateConfig,
    on_version: F,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> Option<UpdateHandle>
where
    F: Fn(GitVersion, GitVersion) + Send + Sync + 'static,
{
    if !cfg.root.is_dir() {
        return None;
    }
    let top = run_git(
        &cfg.root,
        &["rev-parse", "--show-toplevel"],
        DEFAULT_GIT_TIMEOUT_MS,
        None,
    )
    .await;
    if !top.ok || !same_path(Path::new(&top.out), &cfg.root) {
        return None;
    }

    let up = run_git(
        &cfg.root,
        &["rev-parse", "--abbrev-ref", "@{upstream}"],
        DEFAULT_GIT_TIMEOUT_MS,
        None,
    )
    .await;
    let upstream = if up.ok && !up.out.is_empty() {
        Some(up.out)
    } else {
        None
    };

    let initial = version_of_cancellable(&cfg.root, None).await;
    let version = Arc::new(Mutex::new(initial));
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let task = {
        let root = cfg.root;
        let fetch_dur = Duration::from_millis(cfg.fetch_ms);
        let check_dur = Duration::from_millis(cfg.check_ms.max(5));
        let version = Arc::clone(&version);

        tokio::spawn(async move {
            let mut last_fetch: Option<Instant> = None;
            let mut said: HashMap<&'static str, Option<String>> = HashMap::new();

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                if last_fetch.is_none_or(|t| t.elapsed() >= fetch_dur) {
                    last_fetch = Some(Instant::now());
                    let fetched = run_git(
                        &root,
                        &["fetch", "--quiet"],
                        NETWORK_GIT_TIMEOUT_MS,
                        Some(shutdown_rx.clone()),
                    )
                    .await;
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    let msg = if fetched.ok {
                        None
                    } else {
                        Some(format!("could not fetch: {}", fetched.why))
                    };
                    say(&mut said, "fetch", msg, &*log);
                }

                if *shutdown_rx.borrow() {
                    break;
                }

                let outcome = fast_forward_cancellable(&root, Some(&shutdown_rx)).await;
                if *shutdown_rx.borrow() {
                    break;
                }

                if matches!(outcome, FastForwardOutcome::Moved { .. }) {
                    said.remove("pull");
                    if let Some(msg) = describe_outcome(&outcome) {
                        log(&msg);
                    }
                } else {
                    say(&mut said, "pull", describe_outcome(&outcome), &*log);
                }

                if let Some(next) = version_of_cancellable(&root, Some(&shutdown_rx)).await {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    let changed = {
                        let mut guard = version.lock().unwrap();
                        match guard.as_ref() {
                            None => {
                                *guard = Some(next);
                                None
                            }
                            Some(cur) if *cur != next => {
                                let prev = cur.clone();
                                *guard = Some(next.clone());
                                Some((next, prev))
                            }
                            Some(_) => None,
                        }
                    };
                    if let Some((next_v, prev_v)) = changed {
                        on_version(next_v, prev_v);
                    }
                }

                if wait_or_shutdown(&mut shutdown_rx, check_dur).await {
                    break;
                }
            }
        })
    };

    Some(UpdateHandle {
        upstream,
        version,
        shutdown_tx,
        task: tokio::sync::Mutex::new(Some(task)),
    })
}

async fn wait_or_shutdown(shutdown_rx: &mut watch::Receiver<bool>, dur: Duration) -> bool {
    if *shutdown_rx.borrow_and_update() {
        return true;
    }
    tokio::select! {
        res = shutdown_rx.changed() => res.is_err() || *shutdown_rx.borrow_and_update(),
        _ = tokio::time::sleep(dur) => *shutdown_rx.borrow(),
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut Option<watch::Receiver<bool>>) {
    match shutdown_rx {
        Some(rx) => {
            if *rx.borrow_and_update() {
                return;
            }
            while rx.changed().await.is_ok() {
                if *rx.borrow_and_update() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        }
        None => std::future::pending::<()>().await,
    }
}

fn say(
    said: &mut HashMap<&'static str, Option<String>>,
    topic: &'static str,
    text: Option<String>,
    log: &dyn Fn(&str),
) {
    if let Some(prev) = said.get(topic) {
        if prev.as_deref() == text.as_deref() {
            return;
        }
    }
    if let Some(ref msg) = text {
        log(msg);
    }
    said.insert(topic, text);
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

async fn run_git(
    root: &Path,
    args: &[&str],
    timeout_ms: u64,
    mut shutdown: Option<watch::Receiver<bool>>,
) -> GitOutput {
    if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
        return GitOutput {
            ok: false,
            out: String::new(),
            why: "stopped".to_string(),
        };
    }

    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // Put git in its own session/process group so killing -pgid also kills HTTPS/SSH helpers.
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return GitOutput {
                ok: false,
                out: String::new(),
                why: first_line(&e.to_string()),
            };
        }
    };

    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out_task = tokio::spawn(read_capped_string(stdout, STDOUT_CAP));
    let err_task = tokio::spawn(read_capped_string(stderr, STDERR_CAP));

    enum WaitExit {
        Done(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }

    let exit = tokio::select! {
        res = child.wait() => WaitExit::Done(res),
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => WaitExit::TimedOut,
        _ = wait_for_shutdown(&mut shutdown) => WaitExit::Cancelled,
    };

    match exit {
        WaitExit::TimedOut | WaitExit::Cancelled => {
            terminate_process_group(&mut child, pid).await;
            out_task.abort();
            err_task.abort();
            let why = if matches!(exit, WaitExit::Cancelled) {
                "stopped"
            } else {
                "timed out"
            };
            GitOutput {
                ok: false,
                out: String::new(),
                why: why.to_string(),
            }
        }
        WaitExit::Done(Ok(st)) => {
            let out = join_or_abort(out_task).await;
            let err = join_or_abort(err_task).await;
            if st.success() {
                GitOutput {
                    ok: true,
                    out: out.trim().to_string(),
                    why: String::new(),
                }
            } else {
                let line = first_line(&err);
                let why = if !line.is_empty() {
                    line
                } else if let Some(code) = st.code() {
                    format!("exit {code}")
                } else {
                    "timed out".to_string()
                };
                GitOutput {
                    ok: false,
                    out: out.trim().to_string(),
                    why,
                }
            }
        }
        WaitExit::Done(Err(e)) => {
            out_task.abort();
            err_task.abort();
            GitOutput {
                ok: false,
                out: String::new(),
                why: first_line(&e.to_string()),
            }
        }
    }
}

async fn terminate_process_group(child: &mut tokio::process::Child, pid: Option<u32>) {
    if let Some(p) = pid {
        signal_process_group(p, SignalKind::Term);
    }
    if tokio::time::timeout(Duration::from_millis(200), child.wait())
        .await
        .is_err()
    {
        if let Some(p) = pid {
            signal_process_group(p, SignalKind::Kill);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

async fn join_or_abort(mut task: JoinHandle<String>) -> String {
    match tokio::time::timeout(Duration::from_millis(100), &mut task).await {
        Ok(Ok(s)) => s,
        _ => {
            task.abort();
            String::new()
        }
    }
}

async fn read_capped_string<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> String {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < cap {
                    let take = (cap - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let stripped = line
        .strip_prefix("fatal: ")
        .or_else(|| line.strip_prefix("error: "))
        .or_else(|| line.strip_prefix("warning: "))
        .unwrap_or(line);
    let redacted = redact_url_credentials(stripped);
    redacted
        .chars()
        .map(|c| {
            if ('\x20'..='\x7E').contains(&c) {
                c
            } else {
                '.'
            }
        })
        .take(160)
        .collect()
}

fn redact_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("://") {
        out.push_str(&rest[..idx + 3]);
        let after = &rest[idx + 3..];
        let end_authority = after
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(after.len());
        let authority = &after[..end_authority];
        // RFC 3986 userinfo terminates at the last '@' in the authority even if the password contains '@'.
        if let Some(at_idx) = authority.rfind('@') {
            if at_idx > 0 {
                rest = &after[at_idx + 1..];
                continue;
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

#[derive(Clone, Copy)]
enum SignalKind {
    Term,
    Kill,
}

#[cfg(unix)]
fn signal_process_group(pid: u32, kind: SignalKind) {
    let sig = match kind {
        SignalKind::Term => libc::SIGTERM,
        SignalKind::Kill => libc::SIGKILL,
    };
    unsafe {
        if libc::kill(-(pid as libc::pid_t), sig) != 0 {
            let _ = libc::kill(pid as libc::pid_t, sig);
        }
    }
}

#[cfg(not(unix))]
fn signal_process_group(_pid: u32, _kind: SignalKind) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_line_strips_git_prefixes_redacts_url_credentials_and_scrubs_control_chars() {
        assert_eq!(
            first_line("\n  fatal: repository 'https://alice:ghp_secret123@github.com/org/repo.git/' not found\nmore"),
            "repository 'https://github.com/org/repo.git/' not found"
        );
        assert_eq!(
            first_line("fatal: repository 'https://user:p@ss@github.com/org/repo.git/' not found"),
            "repository 'https://github.com/org/repo.git/' not found"
        );
        assert_eq!(
            first_line("error: could not access http://oauth2:tok_xyz@127.0.0.1:9999/private"),
            "could not access http://127.0.0.1:9999/private"
        );
        assert_eq!(
            first_line("warning: token https://just_a_token@example.com/path failed"),
            "token https://example.com/path failed"
        );
        assert_eq!(
            first_line("fatal: bad\x07control\tchar and non-ascii — ok"),
            "bad.control.char and non-ascii . ok"
        );
        let long = format!("fatal: {}", "x".repeat(250));
        assert_eq!(first_line(&long).len(), 160);
    }

    #[test]
    fn parse_ls_tree_line_extracts_oid_and_tab_separated_path() {
        assert_eq!(
            parse_ls_tree_line("040000 tree 0123456789abcdef0123456789abcdef01234567\tpublic"),
            Some(("public", "0123456789abcdef0123456789abcdef01234567"))
        );
        assert_eq!(
            parse_ls_tree_line(
                "100644 blob fedcba9876543210fedcba9876543210fedcba98\tpublic/weather/manifest.json"
            ),
            Some((
                "public/weather/manifest.json",
                "fedcba9876543210fedcba9876543210fedcba98"
            ))
        );
        assert_eq!(parse_ls_tree_line("malformed line"), None);
    }

    #[tokio::test]
    async fn git_timeout_escalates_process_group_to_sigkill_even_when_helper_ignores_sigterm() {
        let tmp = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .status()
            .unwrap();

        let pid_file = tmp.path().join("helper.pid");
        let alias = format!(
            "!sh -c 'trap \"\" TERM; (trap \"\" TERM; sleep 30) & echo $! > \"{}\"; wait'",
            pid_file.display()
        );
        std::process::Command::new("git")
            .args(["config", "alias.hang", &alias])
            .current_dir(tmp.path())
            .status()
            .unwrap();

        let started = Instant::now();
        let out = run_git(tmp.path(), &["hang"], 100, None).await;
        assert!(!out.ok);
        assert_eq!(out.why, "timed out");
        assert!(started.elapsed() < Duration::from_secs(2));

        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(helper_pid) = text.trim().parse::<i32>() {
                tokio::time::sleep(Duration::from_millis(60)).await;
                #[cfg(unix)]
                unsafe {
                    assert_ne!(
                        libc::kill(helper_pid, 0),
                        0,
                        "SIGTERM-ignoring helper in git's process group must be killed"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn follow_stop_does_not_lose_wakeup_against_long_check_interval() {
        let tmp = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .status()
            .unwrap();

        let handle = follow(
            UpdateConfig {
                root: tmp.path().to_path_buf(),
                fetch_ms: 120_000,
                check_ms: 30_000,
            },
            |_, _| {},
            Arc::new(|_| {}),
        )
        .await
        .unwrap();

        let started = Instant::now();
        handle.stop().await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stop() hung for {:?}",
            started.elapsed()
        );
    }
}
