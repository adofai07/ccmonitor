use std::collections::HashMap;
use std::io::{self, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, Utc};
use futures_util::StreamExt;

use crate::assets::{resolve_public_dir, AssetSource};
use crate::cost::CostBridge;
use crate::fit::HISTORY_CAPACITY;
use crate::paths::{resolve_binary, Env};
use crate::poller::{
    HttpQuotaFetcher, PollerConfig, PollerEvent, QuotaFetcher, QuotaPoller, QuotaSnapshot,
    DEFAULT_INTERVAL_MS,
};
use crate::providers::{AgyQuotaFetcher, CodexQuotaFetcher};
use crate::server::{self, BackendRuntime, ServerBackends, ServerConfig};
use crate::statusline::{ensure_status_line, run_statusline, EnsureResult, StatusLineOutcome};
use crate::types::Backend;
use crate::usage::{get_quota, LimitReading, LimitState};

const DEFAULT_PORT: u16 = 8787;

const HELP: &str = "\
ccquota — live Claude Code subscription quota

  ccquota json        print the current quota as JSON and exit
  ccquota watch       print a one-line status as each reading comes in
  ccquota serve       run the local HTTP + SSE server (default port 8787); sets Claude Code's
                      status line to the command below if it is unset; run from a git
                      checkout, keeps to its newest commit (see CCQUOTA_UPDATE)
  ccquota statusline  Claude Code's status line: reads the session JSON on stdin, files the
                      usage it carries for the dashboard, prints a short line
  ccquota statusline install
                      set it in Claude Code's settings even if it was taken out before
                      (never over a status line of your own)

Options
  --backend <claude|agy|codex>
                   select quota backend (default: CCQUOTA_BACKEND or claude); for `serve`,
                   sets the default backend while all three remain switchable in the UI
  --help           this message

Environment
  PORT                       server port (default 8787, loopback only)
  CCQUOTA_BACKEND            default backend: claude, agy, or codex (default claude)
  CCQUOTA_AGY_BIN            path to the Antigravity CLI binary (default `agy` on PATH)
  CCQUOTA_CODEX_BIN          path to the Codex CLI binary (default `codex` on PATH)
  CODEX_HOME                 Codex config/sessions directory (default ~/.codex)
  ANTIGRAVITY_APP_DATA_DIR   Antigravity app data directory (default ~/.gemini/antigravity-cli)
  CLAUDE_CONFIG_DIR          Claude Code's config directory: its .credentials.json, and the
                             settings.json serve sets the status line in (default ~/.claude)
  CCQUOTA_CREDENTIALS_PATH   full path to the credentials file, overrides the above; its
                             account is the one in the .claude.json beside it
  CCQUOTA_PUBLIC_DIR         serve static assets from this disk directory unconditionally,
                             never falling back to embedded assets
  XDG_CACHE_HOME             where the sample history and the status line's reports are kept
                             (default ~/.cache); set for serve, it goes into the status line
  XDG_STATE_HOME             where a status line you took out is remembered (default
                             ~/.local/state)
  CCQUOTA_INTERVAL_MS        poll interval (default 120000; the endpoint refuses
                             sustained rates much above 0.83 req/min)
  CCQUOTA_RAW=1              add the raw upstream body to `json` output (debug)
  CCQUOTA_STATUSLINE=off     never touch Claude Code's status line setting
  CCQUOTA_UPDATE=off         serve neither fetches and fast-forwards its git checkout nor
                             reloads open dashboards on public/ changes or logs Rust changes
";

pub fn run(env: Env, args: Vec<String>) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let mut out = io::stdout().lock();
        let _ = out.write_all(HELP.as_bytes());
        let _ = out.flush();
        return 0;
    }

    let (cli_backend, positional) = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(msg) => return print_failure(&msg),
    };

    let command = positional.first().map(String::as_str).unwrap_or("--help");
    let sub = positional.get(1).map(String::as_str);

    // Statusline hooks run on every Claude reply; return before building Tokio.
    match command {
        "--help" | "-h" | "help" => {
            let mut out = io::stdout().lock();
            let _ = out.write_all(HELP.as_bytes());
            let _ = out.flush();
            return 0;
        }
        "statusline" => return run_statusline_command(&env, sub),
        "json" | "watch" | "serve" => {}
        other => {
            return print_failure(&format!("unknown command: {other}\n\n{HELP}"));
        }
    }

    let backend = match resolve_backend(cli_backend, env.ccquota_backend.as_deref()) {
        Ok(b) => b,
        Err(msg) => return print_failure(&msg),
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => return print_failure(&format!("ERROR: {err}")),
    };

    rt.block_on(async move {
        match command {
            "json" => cmd_json(&env, backend).await,
            "watch" => cmd_watch(&env, backend).await,
            "serve" => cmd_serve(&env, backend).await,
            _ => 1,
        }
    })
}

fn parse_args(args: &[String]) -> Result<(Option<Backend>, Vec<String>), String> {
    let mut cli_backend: Option<Backend> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--backend" {
            let Some(val) = args.get(i + 1) else {
                return Err("--backend requires a value (claude, agy, codex)".to_string());
            };
            cli_backend = Some(val.parse::<Backend>()?);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--backend=") {
            cli_backend = Some(val.parse::<Backend>()?);
            i += 1;
        } else {
            positional.push(arg.clone());
            i += 1;
        }
    }
    Ok((cli_backend, positional))
}

fn resolve_backend(
    cli_backend: Option<Backend>,
    env_backend: Option<&str>,
) -> Result<Backend, String> {
    if let Some(b) = cli_backend {
        return Ok(b);
    }
    if let Some(raw) = env_backend {
        return raw.parse::<Backend>();
    }
    Ok(Backend::Claude)
}

fn run_statusline_command(env: &Env, sub: Option<&str>) -> i32 {
    match sub {
        Some("install") => {
            let exe = resolve_current_exe(env);
            let result = ensure_status_line(env, &exe, true);
            println!("{}", format_statusline_outcome(&result));
            if is_statusline_set(result.outcome) {
                0
            } else {
                1
            }
        }
        Some(other) => print_failure(&format!(
            "unknown statusline command: {other} (`ccquota statusline install`, or none)"
        )),
        None => {
            let stdin = io::stdin();
            let is_tty = stdin.is_terminal();
            let mut stdout = io::stdout().lock();
            let now_ms = Utc::now().timestamp_millis();
            run_statusline(env, stdin, is_tty, &mut stdout, now_ms);
            let _ = stdout.flush();
            0
        }
    }
}

async fn cmd_json(env: &Env, backend: Backend) -> i32 {
    let result = match backend {
        Backend::Claude => {
            let client = match reqwest::Client::builder().build() {
                Ok(c) => c,
                Err(err) => return print_failure(&format!("ENET: {err}")),
            };
            get_quota(&client, env).await
        }
        Backend::Agy => AgyQuotaFetcher::new().fetch(env).await,
        Backend::Codex => CodexQuotaFetcher::new().fetch(env).await,
    };
    match result {
        Ok(quota) => match serde_json::to_string_pretty(&quota) {
            Ok(json) => {
                println!("{json}");
                0
            }
            Err(err) => print_failure(&format!("ERROR: {err}")),
        },
        Err(err) => print_failure(&format!("{}: {}", err.code, err.message)),
    }
}

async fn cmd_watch(env: &Env, backend: Backend) -> i32 {
    let port = env.port.unwrap_or(DEFAULT_PORT);
    let url = format!("http://127.0.0.1:{port}");
    if stream_from_loopback(&url, backend).await {
        return 0;
    }

    let fetcher: Arc<dyn QuotaFetcher> = match backend {
        Backend::Claude => {
            let client = match reqwest::Client::builder().build() {
                Ok(c) => c,
                Err(err) => return print_failure(&format!("ENET: {err}")),
            };
            Arc::new(HttpQuotaFetcher::new(client))
        }
        Backend::Agy => Arc::new(AgyQuotaFetcher::new()),
        Backend::Codex => Arc::new(CodexQuotaFetcher::new()),
    };
    let poller = QuotaPoller::new_for_backend(
        PollerConfig {
            env: env.clone(),
            interval_ms: env.ccquota_interval_ms.unwrap_or(DEFAULT_INTERVAL_MS),
            capacity: HISTORY_CAPACITY,
        },
        backend,
        fetcher,
    );
    let mut rx = poller.subscribe();
    poller.start();

    let shutdown = server::wait_for_shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                poller.stop();
                return 0;
            }
            ev = rx.recv() => {
                match ev {
                    Ok(PollerEvent::Update(snapshot)) => {
                        println!("{}", format_watch_line(&snapshot));
                        let _ = io::stdout().flush();
                    }
                    Ok(PollerEvent::Error { code, detail, snapshot }) => {
                        println!("{}  [{code}: {detail}]", format_watch_line(&snapshot));
                        let _ = io::stdout().flush();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return 0,
                }
            }
        }
    }
}

async fn stream_from_loopback(url: &str, backend: Backend) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };

    let stream_url = match backend {
        Backend::Claude => format!("{url}/api/stream"),
        other => format!("{url}/api/stream?backend={}", other.as_str()),
    };
    let Ok(res) = client
        .get(stream_url)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()
        .await
    else {
        return false;
    };
    if !res.status().is_success() {
        return false;
    }

    match backend {
        Backend::Claude => println!("following {url} — no second poller started"),
        other => println!("following {url} ({other}) — no second poller started"),
    }
    let _ = io::stdout().flush();

    let mut stream = res.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let shutdown = server::wait_for_shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => return true,
            maybe_chunk = stream.next() => {
                let Some(Ok(chunk)) = maybe_chunk else {
                    println!("feed closed — the server stopped");
                    let _ = io::stdout().flush();
                    return true;
                };
                for &b in &chunk {
                    if b != b'\r' {
                        buffer.push(b);
                    }
                }
                while let Some(cut) = find_frame_boundary(&buffer) {
                    let frame_bytes = buffer[..cut].to_vec();
                    buffer.drain(..cut + 2);
                    if let Ok(frame) = std::str::from_utf8(&frame_bytes) {
                        if let Some(snapshot) = parse_sse_snapshot_frame(frame) {
                            println!("{}", format_watch_line(&snapshot));
                            let _ = io::stdout().flush();
                        }
                    }
                }
            }
        }
    }
}

fn find_frame_boundary(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\n\n")
}

fn parse_sse_snapshot_frame(frame: &str) -> Option<QuotaSnapshot> {
    let has_named_non_message_event = frame.lines().any(|line| {
        line.strip_prefix("event:")
            .is_some_and(|ev| ev.trim() != "message")
    });
    if has_named_non_message_event {
        return None;
    }
    let data: String = frame
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim))
        .collect();
    if data.is_empty() {
        return None;
    }
    serde_json::from_str::<QuotaSnapshot>(&data).ok()
}

async fn cmd_serve(env: &Env, default_backend: Backend) -> i32 {
    let current_exe = resolve_current_exe(env);
    let (public_source, git_root) = match resolve_public_dir(env, &current_exe) {
        Some(dir) => {
            let root = dir.parent().map(Path::to_path_buf);
            (AssetSource::Disk(dir), root)
        }
        // Standalone embedded mode forces git_root = None so unrelated working-directory repos are untouched.
        None => (AssetSource::Embedded, None),
    };

    let client = match reqwest::Client::builder().build() {
        Ok(c) => c,
        Err(err) => return print_failure(&format!("ENET: {err}")),
    };
    let interval_ms = env.ccquota_interval_ms.unwrap_or(DEFAULT_INTERVAL_MS);
    let ccusage_bin = resolve_binary(env, None, "ccusage");

    let mut runtimes = HashMap::new();
    for backend in Backend::ALL {
        let fetcher: Arc<dyn QuotaFetcher> = match backend {
            Backend::Claude => Arc::new(HttpQuotaFetcher::new(client.clone())),
            Backend::Agy => Arc::new(AgyQuotaFetcher::new()),
            Backend::Codex => Arc::new(CodexQuotaFetcher::new()),
        };
        let poller = Arc::new(QuotaPoller::new_for_backend(
            PollerConfig {
                env: env.clone(),
                interval_ms,
                capacity: HISTORY_CAPACITY,
            },
            backend,
            fetcher,
        ));
        let cost = Arc::new(CostBridge::for_backend(ccusage_bin.clone(), backend));
        runtimes.insert(backend, BackendRuntime { poller, cost });
    }
    let backends = ServerBackends::new(default_backend, runtimes);

    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|text: &str| {
        println!("{}  {text}", local_clock());
        let _ = io::stdout().flush();
    });

    let cfg = ServerConfig {
        env: env.clone(),
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: env.port.unwrap_or(DEFAULT_PORT),
        public_source,
        git_root,
    };

    let handle = match server::serve_multi(cfg, backends, log).await {
        Ok(h) => h,
        Err(err) => return print_failure(&format!("{}: {err}", io_error_code(&err))),
    };

    println!("ccquota serving on {}", handle.url);
    println!("  /api/backends  /api/quota  /api/stream  /api/history  /api/cost  /healthz");
    println!("  backends: claude, agy, codex (default: {default_backend})");
    if handle.following_active {
        let pulls = match handle.following_upstream.as_deref() {
            Some(up) => format!(
                "fetches {up} every 2 min and fast-forwards when nothing here is uncommitted"
            ),
            None => "no upstream to pull from".to_string(),
        };
        println!(
            "  updates: {pulls}; a new commit reloads open dashboards (CCQUOTA_UPDATE=off to stop)"
        );
    }

    let sl = ensure_status_line(env, &current_exe, false);
    if !is_statusline_quiet(sl.outcome) {
        println!("  status line: {}", format_statusline_outcome(&sl));
    }
    let _ = io::stdout().flush();

    server::wait_for_shutdown_signal().await;
    handle.shutdown().await;
    0
}

fn resolve_current_exe(env: &Env) -> PathBuf {
    let proc_arg0 = std::env::args_os().next().map(PathBuf::from);
    if let Some(ref argv0) = env.argv0 {
        if proc_arg0.as_ref() != Some(argv0) && argv0.components().count() > 1 {
            return argv0.clone();
        }
    }
    std::env::current_exe()
        .ok()
        .or_else(|| env.argv0.clone())
        .unwrap_or_default()
}

fn io_error_code(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::AddrInUse => "EADDRINUSE",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
        _ => "ERROR",
    }
}

fn is_statusline_quiet(outcome: StatusLineOutcome) -> bool {
    matches!(
        outcome,
        StatusLineOutcome::Off | StatusLineOutcome::NoClaude
    )
}

fn is_statusline_set(outcome: StatusLineOutcome) -> bool {
    matches!(
        outcome,
        StatusLineOutcome::Installed
            | StatusLineOutcome::Updated
            | StatusLineOutcome::Present
            | StatusLineOutcome::Feeds
    )
}

fn format_statusline_outcome(res: &EnsureResult) -> String {
    let base = match res.outcome {
        StatusLineOutcome::Installed => "set Claude Code's status line (it was unset) — the dashboard now updates after every Claude Code reply; a session opened on an older Claude Code may need a restart to pick it up",
        StatusLineOutcome::Updated => "pointed Claude Code's status line at this copy of ccquota and its cache directory",
        StatusLineOutcome::Present => "Claude Code's status line is ccquota's",
        StatusLineOutcome::Theirs => "Claude Code has a status line of your own, left as it is — the dashboard takes its readings if it runs `ccquota statusline`, and polls the endpoint otherwise",
        StatusLineOutcome::Feeds => "Claude Code has a status line of your own that also runs ccquota's, left as it is",
        StatusLineOutcome::Removed => "left out of Claude Code's status line, as you took it out — `ccquota statusline install` puts it back",
        StatusLineOutcome::Invalid => "Claude Code's settings.json is not valid JSON, so it was left alone — polling the endpoint instead",
        StatusLineOutcome::Busy => "Claude Code's settings.json changed while being updated; trying again next start",
        StatusLineOutcome::Failed => "could not update Claude Code's settings.json",
        StatusLineOutcome::Off => "CCQUOTA_STATUSLINE is off, so Claude Code's settings were left alone",
        StatusLineOutcome::NoClaude => "found no Claude Code config directory (CLAUDE_CONFIG_DIR, or ~/.claude) to set it in",
        StatusLineOutcome::Unsupported => "not set on Windows, where Claude Code may run it through PowerShell — polling the endpoint instead",
    };

    if res.outcome == StatusLineOutcome::Failed {
        if let Some(ref code) = res.code {
            return format!("{base} ({code})");
        }
    }
    if res.hooks_off {
        let what = if res.outcome == StatusLineOutcome::Installed {
            "set Claude Code's status line (it was unset)"
        } else {
            "Claude Code's status line is ccquota's"
        };
        return format!(
            "{what}, but disableAllHooks is on in those settings, and with it Claude Code runs no status line of yours — polling the endpoint instead"
        );
    }
    base.to_string()
}

fn format_watch_line(snapshot: &QuotaSnapshot) -> String {
    let clock = local_clock();
    let cells: Vec<String> = snapshot
        .quota
        .limits
        .iter()
        .map(|l| {
            let pct = match l.percent {
                None => "  --".to_string(),
                Some(p) => format!("{:>3}%", p.floor() as i64),
            };
            format!(
                "{} {pct} {:<8} {:>7}",
                l.key,
                limit_state_str(l.state),
                format_resets(l)
            )
        })
        .collect();
    let stale_suffix = if snapshot.stale { "  (stale)" } else { "" };
    format!("{clock}  {}{stale_suffix}", cells.join(" │ "))
}

fn limit_state_str(state: LimitState) -> &'static str {
    match state {
        LimitState::Unknown => "unknown",
        LimitState::Normal => "normal",
        LimitState::Warning => "warning",
        LimitState::Critical => "critical",
        LimitState::Exhausted => "exhausted",
    }
}

fn format_resets(limit: &LimitReading) -> String {
    if limit.state == LimitState::Unknown {
        return "no data".to_string();
    }
    if limit.dormant {
        return "dormant".to_string();
    }
    match limit.resets_in_seconds {
        None => "--".to_string(),
        Some(seconds) => format_duration(seconds.max(0)),
    }
}

fn format_duration(seconds: i64) -> String {
    let d = seconds / 86_400;
    let h = (seconds % 86_400) / 3_600;
    let m = (seconds % 3_600) / 60;
    let s = seconds % 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m {s:02}s")
    }
}

fn local_clock() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

fn print_failure(message: &str) -> i32 {
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "ccquota: {message}");
    let _ = stderr.flush();
    1
}
