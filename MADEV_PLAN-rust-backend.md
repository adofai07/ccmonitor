## Plan: Rewrite ccquota CLI and Backend in Rust

Replace the Node.js `ccquota` CLI and backend (`bin/ccquota.js`, `src/*.js`) with a root Rust crate (`Cargo.toml`, `src/*.rs`, `tests/*.rs`), leaving the browser frontend (`public/`—all 7 themes, `public/weather/wx.js`, fonts, sprites, and weather assets) untouched. The Rust binary preserves full behavioral parity across CLI subcommands, read-only OAuth/Keychain credentials, cross-process polling and burn-rate projection, symlink-safe status-line installation, git-driven `public/` reload, disk-first/embedded static asset serving, and the loopback HTTP/SSE server; Node remains only for frontend build tools (`tools/*.mjs`) and frontend/asset tests.

**Context**
Rewrite `ccmonitor` (`ccquota`) from Node.js to Rust with `public/` unchanged, preserving parity with `README.md`, `SPEC-ui.md`, and `test/*.test.js` after resolving four Rust design choices (self-update, static asset delivery, Node tools/tests fate, browser-tab vs desktop shell). Work lands on `feature/rust-backend`, merging `main` before finalization.
Mode: auto — since before Phase 5 sign-off

**Terms**
- **account key** — 12-hex-char SHA-256 prefix scoping history, backoff, and status-line reports (`poll_account_key` when `CCQUOTA_CREDENTIALS_PATH` is set, `account_key` from `.claude.json` `oauthAccount.accountUuid`, or `"default"`).
- **burn-rate fit** — exact DP BIC segmentation (`run_start`) over the newest 360 samples with `half_step` deadband (`0.5` on exact integer percentages, `0.0` otherwise) and `1/12` residual variance floor, isolating the current regime for cap ETA and uncertainty.
- **cove assets** — the 114 Weather theme `.glb`/`.webp` files under `public/weather/` indexed by `public/weather/manifest.json` (degrading to `WEATHER_EMPTY = {"v":1,"models":[],"terrain":[],"files":{}}` if missing/malformed).
- **hybrid asset mode** — POSIX-hardened disk serving whenever `CCQUOTA_PUBLIC_DIR` is set or a checkout `public/index.html` is found, falling back to compile-time embedded allowlisted assets (`rust-embed` in `--release`) only when run standalone without disk `public/`.
- **public message** — sanitized error string mapped from internal error codes (`public_message`) for HTTP/SSE responses so home/credential paths and stderr never leak to browsers while CLI/stderr keep details.
- **removal memory** — `${XDG_STATE_HOME:-~/.local/state}/ccusageviz/statusline-installed.json` (with read fallback to legacy `${XDG_CACHE_HOME:-~/.cache}/ccusageviz/statusline-installed.json`) recording canonical `settings.json` paths so `serve` never re-installs a user-removed status line.
- **request floor** — cross-process minimum interval (`round(interval_ms / 2)`, 60 s default) via `$XDG_CACHE_HOME/ccusageviz/last-request` guarded by exclusive `last-request.lock` (`O_CREAT | O_EXCL`, 5 s stale-lock reap).
- **status-line report** — per-session JSON (`statusline-<account>-<sessionKey>.json`, `v: 2`, 5 min freshness) written in one non-atomic write by `ccquota statusline` on Claude Code replies and merged into poll snapshots via `with_report`, `with_held`, and `report_conflicts`.

**Decisions**
- *With user:*
  - **Git-driven `public/` reload only (A1):** From a git checkout root in disk asset mode (`CCQUOTA_UPDATE=off` disables; `git_root` is `None` in embedded mode so standalone binaries never touch unrelated repos), run non-interactive `git fetch` (120 s) and `git merge --ff-only` (30 s check); emit SSE `event: version` on `public/` `HEAD` changes, reload the cove assets manifest allowlist in memory on `public/weather/manifest.json` changes, and log once to rebuild/restart when Rust sources (`Cargo.toml`, `Cargo.lock`, `src/`) change → live frontend reload and `update.test.js` parity without unattended `cargo build` or release CI.
  - **Hybrid asset mode (A2):** Resolve disk `public/` in order: `CCQUOTA_PUBLIC_DIR` (unconditional disk mode—never silently falling back to embedded if missing/malformed) → executable-adjacent / repo-root walk (`public/index.html`) → CWD; enforce POSIX hardening (`O_RDONLY | O_NONBLOCK`, `fstat` inode/dev match vs `realpath`, canonical containment, `nlink == 1`, regular file) and strict `WEATHER_EMPTY` degradation on missing/malformed `manifest.json`. Fall back to `rust-embed` (`--release`; disk in debug) only when no disk `public/` is configured/found, enforcing identical allowlist exclusions (`README.md`, `LICENSE.txt`, font license files) → checkout live-reload, hardlink parity, and standalone `cargo install --path .` portability.
  - **Rust backend + `cargo test`, Node for frontend tools only (A3):** Root crate (`Cargo.toml`, `Cargo.lock`, `src/*.rs`, `tests/*.rs`); delete `bin/ccquota.js`, `src/*.js`, `test/{account,fit,update}.test.js`, `test/sandbox.js`, and the Node server half of `test/weather-assets.test.js`; port backend unit/integration/parity tests to `cargo test`; keep `tools/{build-weather,zones}.mjs`, `test/{build-weather,weather-place}.test.js`, and pure asset checks in `test/weather-assets.test.js`, narrowing `package.json` to dev/frontend scripts → avoids dual-backend drift and `src/` collision while keeping `node:vm`/`Intl` frontend checks.
  - **Browser-tab + CLI delivery (A4):** Keep CLI (`json`, `watch`, `serve`, `statusline`, `statusline install`) + loopback HTTP/SSE server (`127.0.0.1:8787`) in the user's browser with `public/` unchanged → avoids `WKWebView`/`WebKitGTK` WebGL2 regressions on Weather and preserves sub-5 ms `statusline` hook execution.
- *Without user:*
  - **Async server + sync `statusline` fast-path:** `tokio` + `axum` + `reqwest` (`rustls-tls-native-roots` for corporate/local CA proxies and TLS error classification; `.no_proxy()` on `watch`'s loopback SSE client) for `serve`/`watch`/`json`; run `statusline` and `statusline install` synchronously in `main()` before building Tokio. Pre-routing Axum middleware enforces loopback `Host`/`Origin` (403) and `GET`/`HEAD` (405) with security headers, and `/api/stream` explicitly rejects `HEAD` with 405 (overriding Axum's implicit `HEAD` on `routing::get`).
  - **macOS Keychain via `/usr/bin/security`:** On `.credentials.json` `ENOENT` (macOS, `CCQUOTA_CREDENTIALS_PATH` unset), run `/usr/bin/security find-generic-password -a <USER|username|"claude-code-user"> -w -s "Claude Code-credentials"` (5 s timeout, piped stderr, exit 51 → locked keychain), never caching/refreshing tokens → avoids per-rebuild Keychain ACL prompts on unsigned/ad-hoc Rust binaries under `SecItemCopyMatching`, matching `src/credentials.js:40-52`.
  - **Crate/binary naming & legacy `statusline` upgrade:** Crate `ccusageviz` (`0.1.0`, exposed on `/healthz` via `env!("CARGO_PKG_VERSION")`), binary `ccquota`; `stableNode()` → `stable_exe()` (Homebrew Cellar, Nix/Guix store, Snap); `is_ours()`/`feeds_ours()` match both legacy 3-word Node (`*node* *bin/ccquota.js statusline`) and native 2-word (`*ccquota[.cmd|.exe] statusline`) commands → auto-upgrades existing Node `settings.json` (`Updated`).
  - **Direct XDG paths, shared foundation & schema parity:** Resolve `cache_dir` (`${XDG_CACHE_HOME:-~/.cache}/ccusageviz`), `state_dir` (`${XDG_STATE_HOME:-~/.local/state}/ccusageviz`), and `claude_dir` (`${CLAUDE_CONFIG_DIR:-~/.claude}`) directly from env + home (not `dirs`, which maps macOS to `~/Library/Caches`). Put shared wire/time primitives (`PublicError`/`public_message`, `Report*`, `ROUNDING`, `format_iso_ms`/`parse_iso_ms`) in `src/types.rs` (built in Phase 1) so parallel Phase 2 modules compile and test independently. Preserve exact filenames, JSON/JSONL schemas, UTC ms ISO timestamps (`YYYY-MM-DDTHH:MM:SS.sssZ`), integer mark formatting (`r12:340`, never `12.0`), single-write status-line reports, HTTP public message sanitization, and JS `NaN <= now` (`false`) semantics for `resetsAt: null`.
  - **Testable env & transport injection:** Rust edition `2021` with explicit `Env` snapshots (including `cwd: PathBuf` for parallel-safe relative-path tests) and `QuotaFetcher` trait instead of mutating process env or global fetch.
  - **External `ccusage` subprocess bridge:** `src/cost.rs` runs `ccusage claude daily --json --breakdown` (20 s timeout, 32 MiB stdout cap, 5 min TTL single-flight stale-while-revalidate, local-date 7-day window, `SIGTERM` on shutdown, 5-min rate-limited stderr logging capped at 2,000 bytes) returning sanitized public message errors → `/api/cost` parity without duplicating transcript pricing.
  - **Repo hygiene & docs:** Add `target/` to `.gitignore`; update `README.md` (`Run`, `Staying on the newest commit`, `Layout`) for Cargo/Rust while keeping all API, polling, status-line, and security contracts intact.

**Naming & signatures**
Root `Cargo.toml`: `package.name = "ccusageviz"`, `version = "0.1.0"`, `edition = "2021"`, `[lib] name = "ccquota"`, `[[bin]] name = "ccquota"`. Pinned cross-module contracts, primary entry points, and JSON/on-disk wire schemas (single-row internal helpers and constants left to implementers):

```rust
// src/paths.rs
#[derive(Clone, Debug)]
pub struct Env {
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub xdg_cache_home: Option<PathBuf>,
    pub xdg_state_home: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub ccquota_credentials_path: Option<PathBuf>,
    pub ccquota_statusline: Option<String>,
    pub ccquota_update: Option<String>,
    pub ccquota_interval_ms: Option<u64>,
    pub ccquota_raw: bool,
    pub ccquota_public_dir: Option<PathBuf>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub path_var: Option<OsString>,
    pub argv0: Option<PathBuf>,
}
impl Env { pub fn from_process() -> Self; }
pub fn cache_dir(env: &Env) -> PathBuf;
pub fn state_dir(env: &Env) -> PathBuf;
pub fn claude_dir(env: &Env) -> PathBuf;
pub fn settled_path(path: &Path) -> PathBuf;
pub fn sha256_prefix(input: &str, hex_len: usize) -> String;

// src/types.rs — shared foundation built in T1 for parallel Phase 2 modules
pub const ROUNDING: f64 = 1.0;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicError { pub code: String, pub message: String }
pub fn public_message(code: &str) -> &'static str;
pub fn format_iso_ms(epoch_ms: i64) -> String;
pub fn parse_iso_ms(iso: &str) -> Option<i64>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportLimit {
    pub percent: f64,
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fell: Option<bool>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReportLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<ReportLimit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly: Option<ReportLimit>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report { pub v: u32, pub at: i64, pub limits: ReportLimits, pub mark: Option<String> } // v == 2

// src/credentials.rs
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub access_token: String,
    pub expires_at: Option<i64>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialsError { pub code: &'static str, pub message: String } // ENOCREDS | EBADCREDS
pub fn redact(token: &str) -> String;
pub fn credentials_path(env: &Env) -> PathBuf;
pub fn read_credentials(env: &Env) -> Result<Credentials, CredentialsError>;
pub fn account_key(env: &Env) -> String;
pub fn poll_account_key(env: &Env) -> String;

// src/usage.rs
#[derive(Clone, Debug)]
pub struct UsageError {
    pub code: &'static str, // ENOCREDS | EBADCREDS | ENET | EAUTH | ERATE | EAPI | EUNKNOWN
    pub message: String,
    pub status: Option<u16>,
    pub retry_after_seconds: Option<f64>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LimitState { Unknown, Normal, Warning, Critical, Exhausted }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitReading {
    pub key: String, // "session" | "weekly" | "fable"
    pub label: String,
    pub percent: Option<f64>,
    pub state: LimitState,
    pub dormant: bool,
    pub is_active: bool,
    pub resets_at: Option<String>,
    pub resets_in_seconds: Option<i64>,
    pub window_seconds: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanInfo { pub subscription_type: Option<String>, pub rate_limit_tier: Option<String> }
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowThreshold { pub window_seconds: u64 }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowThresholds { pub session: WindowThreshold, pub weekly: WindowThreshold, pub fable: WindowThreshold } // fixed session/weekly/fable key order
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedThresholds {
    pub warning_floor_percent: f64,
    pub exhausted_percent: f64,
    pub critical_percent: f64,
    pub windows: WindowThresholds,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraUsage { pub enabled: bool, pub disabled_reason: Option<String> }
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub fetched_at: String,
    pub plan: PlanInfo,
    pub limits: Vec<LimitReading>,
    pub thresholds: ResolvedThresholds,
    pub extra_usage: ExtraUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<serde_json::Value>, // Some(Value::Null) or Some(raw) ONLY when env.ccquota_raw == true
}
pub fn seconds_until(iso: Option<&str>, now_ms: i64) -> Option<i64>;
pub fn normalize(raw: Option<&serde_json::Value>, plan: PlanInfo, include_raw: bool, now_ms: i64) -> Quota;
pub fn empty_quota(include_raw: bool, now_ms: i64) -> Quota;
pub fn with_report(quota: Option<&Quota>, report: &Report, now_ms: i64) -> Quota;
pub fn report_conflicts(quota: Option<&Quota>, report: &Report, now_ms: i64) -> bool;
pub fn with_held(quota: &Quota, held: Option<&Quota>, now_ms: i64) -> Quota;
pub async fn fetch_usage(client: &reqwest::Client, url: &str, creds: &Credentials) -> Result<serde_json::Value, UsageError>;
pub async fn get_quota(client: &reqwest::Client, env: &Env) -> Result<Quota, UsageError>;

// src/fit.rs
pub const HISTORY_CAPACITY: usize = 360;
pub const HISTORY_KEPT: usize = 14_400;
pub const HISTORY_KEYS: [&str; 3] = ["session", "weekly", "fable"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sample { pub t: i64, pub p: [Option<f64>; 3] }
#[derive(Clone, Copy, Debug)]
pub struct Point { pub t: i64, pub p: f64 }
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FitResult {
    pub key: String,
    pub burn_percent_per_hour: Option<f64>,
    pub se_rate_percent_per_hour: Option<f64>,
    pub projected_at: Option<i64>,
    pub eta_uncertainty_seconds: Option<i64>,
    pub provisional: bool,
    pub since_t: Option<i64>,
    pub sample_count: usize,
    pub span_ms: i64,
    pub delta_percent: f64,
    pub min_sample_count: usize,
}
pub fn run_start(points: &[Point]) -> usize;
pub fn fit_key(samples: &[Sample], key: &str, resets_at: Option<&str>, max_gap_ms: i64, now_ms: i64) -> FitResult;

// src/statusline.rs
pub const FRESH_MS: i64 = 300_000;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusLineOutcome {
    Installed, Updated, Present, Theirs, Feeds, Removed, Invalid, Busy, Failed, Off, NoClaude, Unsupported,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnsureResult { pub outcome: StatusLineOutcome, pub hooks_off: bool, pub code: Option<String> }
pub fn report_prefix(account: &str) -> String;
pub fn report_path(env: &Env, account: &str, session_id: Option<&str>) -> PathBuf;
pub fn read_report(path: &Path) -> Option<Report>;
pub fn record_reading(path: &Path, input: &serde_json::Value, limits: &ReportLimits, now_ms: i64) -> bool; // renamed from JS fileReading for Rust verb clarity
pub fn run_statusline(env: &Env, stdin: impl io::Read + Send + 'static, stdin_is_tty: bool, stdout: &mut impl io::Write, now_ms: i64);
pub fn ensure_status_line(env: &Env, current_exe: &Path, force: bool) -> EnsureResult;

// src/poller.rs
pub const DEFAULT_INTERVAL_MS: u64 = 120_000;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    #[serde(flatten)]
    pub quota: Quota,
    pub source: Option<String>, // "poll" | "statusline" | null
    pub stale: bool,
    pub has_data: bool,
    pub booted_at: String,
    pub stale_since: Option<String>,
    pub stale_seconds: Option<i64>,
    pub last_error: Option<PublicError>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySpan { pub span_seconds: f64, pub kept_from: Option<i64> } // always emits keptFrom (null if empty) when ?span= is given
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    Error { code: String, detail: String, snapshot: QuotaSnapshot },
}
#[async_trait::async_trait]
pub trait QuotaFetcher: Send + Sync {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError>;
}
pub struct HttpQuotaFetcher { /* owns reqwest::Client; defaults to USAGE_URL */ }
impl HttpQuotaFetcher {
    pub fn new(client: reqwest::Client) -> Self;
    pub fn with_url(client: reqwest::Client, url: String) -> Self; // loopback mock tests only (never env-configured)
}
pub struct PollerConfig { pub env: Env, pub interval_ms: u64, pub capacity: usize }
pub struct QuotaPoller { /* Arc<Mutex<PollerState>> + broadcast::Sender<PollerEvent> */ }
impl QuotaPoller {
    pub fn new(config: PollerConfig, fetcher: Arc<dyn QuotaFetcher>) -> Self;
    pub fn start(&self);
    pub fn stop(&self);
    pub fn subscribe(&self) -> broadcast::Receiver<PollerEvent>;
    pub fn snapshot(&self, now_ms: i64) -> QuotaSnapshot;
    pub fn history(&self, now_ms: i64) -> HistoryPayload;
    pub fn history_span(&self, span_seconds: f64, now_ms: i64) -> HistoryPayload;
    pub fn check_report(&self, now_ms: i64);
    pub async fn tick_once(&self);
    pub fn account(&self) -> String;
}

// src/cost.rs
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelCost { pub name: String, pub cost: f64 }
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostPayload {
    pub fetched_at: String,
    pub seven_day_total: f64,
    pub models: Vec<ModelCost>,
    pub stale: bool,
    pub error: Option<PublicError>,
}
pub struct CostBridge { /* TTL cache + single-flight + active child PID */ }
impl CostBridge {
    pub fn new(bin: impl Into<OsString>) -> Self;
    pub async fn get_cost(&self) -> CostPayload;
    pub async fn stop(&self);
}

// src/update.rs
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitVersion { pub page: Option<String>, pub server: String, pub manifest: Option<String> }
pub struct UpdateConfig { pub root: PathBuf, pub fetch_ms: u64, pub check_ms: u64 }
pub struct UpdateHandle { pub upstream: Option<String>, /* version + shutdown handle */ }
impl UpdateHandle { pub fn version(&self) -> Option<GitVersion>; pub async fn stop(&self); }
pub async fn follow<F>(cfg: UpdateConfig, on_version: F, log: Arc<dyn Fn(&str) + Send + Sync>) -> Option<UpdateHandle>
where F: Fn(GitVersion, GitVersion) + Send + Sync + 'static;

// src/assets.rs
pub const WEATHER_EMPTY: &str = r#"{"v":1,"models":[],"terrain":[],"files":{}}"#;
#[derive(Clone, Debug)]
pub enum AssetSource { Disk(PathBuf), Embedded }
pub enum AssetError { BadRequest, Forbidden, NotFound }
pub struct AssetResponse { pub bytes: Vec<u8>, pub content_type: &'static str, pub cache_control: Option<&'static str> }
pub fn resolve_public_dir(env: &Env, current_exe: &Path) -> Option<PathBuf>; // Some(dir) unconditionally if env.ccquota_public_dir is set
pub struct AssetStore { /* RwLock<Allowlist> + AssetSource */ }
impl AssetStore {
    pub fn load(source: AssetSource) -> Self;
    pub fn reload_manifest(&self);
    pub fn source(&self) -> &AssetSource;
    pub fn get(&self, url_path: &str) -> Result<AssetResponse, AssetError>;
}

// src/server.rs
pub struct ServerConfig { pub env: Env, pub host: IpAddr, pub port: u16, pub public_source: AssetSource, pub git_root: Option<PathBuf> }
pub struct QuotaServerHandle { pub addr: SocketAddr, pub url: String, pub following_upstream: Option<String>, pub following_active: bool, /* shutdown + set_page */ }
impl QuotaServerHandle { pub fn set_page(&self, id: String); pub async fn shutdown(self); }
pub fn build_router(poller: Arc<QuotaPoller>, assets: Arc<AssetStore>, cost: Arc<CostBridge>, page_tx: watch::Sender<Option<String>>) -> axum::Router;
pub async fn serve(cfg: ServerConfig, poller: Arc<QuotaPoller>, cost: Arc<CostBridge>, log: Arc<dyn Fn(&str) + Send + Sync>) -> io::Result<QuotaServerHandle>;

// src/cli.rs
pub fn run(env: Env, args: Vec<String>) -> i32; // executes Help/Statusline/StatuslineInstall synchronously; builds Tokio only for Json/Watch/Serve
```

`src/update.rs` hashes `Cargo.toml`/`Cargo.lock`/`src` into `server`, `public` into `page`, and `public/weather/manifest.json` into `manifest`. On `manifest` change (Disk mode), `serve()` calls `assets.reload_manifest()` and emits SSE `event: version` for `page`; on `server` change, it logs once `"the server's code changed; rebuild and restart ccquota to run it"`.

**Verification**
- `cargo test` — unit & integration suite:
  - `src/credentials.rs` unit tests + `tests/account.rs`: account key SHA-256 scoping, `CCQUOTA_CREDENTIALS_PATH` sibling/symlink/relative/loose-file isolation (`Env.cwd`), `CLAUDE_CONFIG_DIR` fallback, `redact`, macOS Keychain exit-code mapping (`51` locked vs missing, tested via `src/credentials.rs` unit tests), poller account isolation and `history-<account>.jsonl` pathing.
  - `tests/usage.rs`: `PAYLOAD_KEYS` (incl. `cinder_cove`), `five_hour`/`seven_day`/Fable extraction, `WindowThresholds` JSON key order (`session`/`weekly`/`fable`), `CCQUOTA_RAW=1`, error ordering (`rate_limit_error` in HTTP 200 before status checks; 401/429/403/5xx/timeout/DNS/TLS), `Retry-After`, tier thresholds (`99.75`/`99`/`95`), pace warnings, `with_report`/`with_held`/`report_conflicts` (incl. `resetsAt: null` non-expiry).
  - `tests/fit.rs`: burn-rate fit port of `test/fit.test.js` across whole- and tenth-point rounding offsets (steady `[0.3, 0.65, 1, 1.5, 3] %/hr` ±5%, ETA ±25%, all 6 regime changes ±6%, idle & post-burn stops `0.00` ±0.005, non-null `etaUncertaintySeconds` when `projectedAt` is null, `< 2000 ms` on 360 noisy samples).
  - `src/statusline.rs` unit tests + `tests/statusline.rs`: stdin TTY/2 s/1 MiB limits, marks (`rN:M`, `rN`, `aN`, no `.0`), `< 2.1.251` fallback, baseline `at: 0`, `expires_at - ttl`, 429 hit-100%, `fell: true`, single-write status-line report, stdout `·` rendering, `ensure_status_line` (`CCQUOTA_STATUSLINE`, symlink write-through, dangling symlink rejection, mode preservation, CAS `busy`, `XDG_STATE_HOME` + legacy cache removal memory, legacy Node + native `is_ours`/`feeds_ours` upgrade).
  - `tests/poller.rs`: 120 s ±10% jitter, request floor (`last-request` lock + 5 s stale-lock reap), `backoff-<account>.json` clamping/clearing, 14,400-sample JSONL compaction & corrupt-line skip, status-line report ingestion + `arm_cover_end` stale clamp + 8-day sweep, `follow_account` switching, `EAUTH` single retry, public message sanitization.
  - `tests/cost.rs`: fake `ccusage` script — 7-day local-date filter, 2-decimal rounding, descending model sort, 5-min TTL single-flight stale-while-revalidate, `ENOCCUSAGE`/`ETIMEOUT`/`EPARSE`/`ECCUSAGE`, `SIGTERM` shutdown.
  - `src/update.rs` unit tests + `tests/update.rs`: `test/update.test.js` port on throwaway repos (`moved`, `current`, `dirty`, untracked conflict, `ahead`, `diverged`, `no-upstream`, `detached`, `version_of` sensitivity for `README.md`/`public/`/`Cargo.toml`/`Cargo.lock`/`src/`/`manifest.json`, `follow` standing-condition log dedupe, non-root rejection, URL credential stripping).
  - `src/assets.rs` unit tests + `tests/server.rs`: `test/weather-assets.test.js:90-217` + SSE `version` port (`Host`/`Origin` → 403, `POST /unknown` & `HEAD /api/stream` → 405 with security headers, exact CSP, `/healthz`, `/api/quota`, `/api/history` omitting `spanSeconds`/`keptFrom` vs `?span=` emitting `"keptFrom": null` on empty history and 400 on bad span, `/api/cost`, SSE initial snapshot + 15 s `ping` + `version` dedupe, disk `nlink == 1` hardlink → 403, FIFO/symlink-escape guards, missing/malformed manifest → `WEATHER_EMPTY` without embedded fallback, manifest live reload, standalone embedded fallback with `git_root = None`).
  - `tests/cli.rs`: `--help`/unknown exit codes, `json`, `watch` SSE piggyback + fallback formatting, `statusline`/`statusline install` exit codes and messages.
- `cargo clippy --all-targets -- -D warnings`
- `cargo build --release`
- `npm test` — retained Node frontend/asset tests (`test/{build-weather,weather-place}.test.js`, pure asset checks in `test/weather-assets.test.js`).
- **E2E**: Run `./target/release/ccquota` in isolated `/tmp/rust-backend/` (`HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME`, `CLAUDE_CONFIG_DIR=/tmp/rust-backend/claude` with synthetic `.claude.json` `oauthAccount.accountUuid`, `CCQUOTA_CREDENTIALS_PATH=/tmp/rust-backend/claude/.credentials.json` absent so Keychain fallback and real upstream calls are disabled, symlinked `settings.json`, real or fake `ccusage` on `PATH`):
  - **Preflight:** `df -Pk /tmp` ≥ 2 GB free; `rustc`/`cargo`/`node`/`git` present; pick two free `127.0.0.1` ports (leaving 8787 untouched if busy).
  - **Steps & pass conditions:**
    1. `--help` exits 0; `bogus` exits 1; `json` (absent sandbox credentials) exits 1 with `ENOCREDS` on stderr.
    2. `statusline install` exits 0, writes `statusLine.command` through symlinked `settings.json` preserving target/mode, and writes `/tmp/rust-backend/state/ccusageviz/statusline-installed.json`; piping two Claude Code JSON replies with advancing `prompt_cache.requests` (`1` → `2`), a future `resets_at`, and recent `prompt_cache.expires_at` to `statusline` exits 0, prints `<model> · week <N>% · <left> left`, and writes a fresh (`at > 0`) `statusline-<account>-<sessionKey>.json` (`v: 2`).
    3. `serve` on port 1 (disk mode): `GET /` 200 `text/html` + exact CSP; `/healthz` `{"ok":true,"version":"0.1.0"}`; `/api/quota` 200 with `hasData: true`, `source: "statusline"`, and the ingested weekly percent; `/api/history` & `/api/history?span=3600` 200 with ≥ 1 sample (`?span=0` → 400); `/api/cost` 200 JSON; `/weather/manifest.json`, one `.glb`, one `.webp`, `/weather/wx.js`, `/fonts/FiraCode-VF.woff2`, `/sprites/train.png` 200 with exact MIME + `cache-control`; `HEAD /api/stream` 405; `Host: evil.example` & `Origin: https://evil.example` 403; `/weather/README.md` 404.
    4. `PORT=<port1> ./target/release/ccquota watch` (one frame): stdout starts with `following http://127.0.0.1:<port1> — no second poller started` and prints a `│`-delimited quota line.
    5. Copy `./target/release/ccquota` to `/tmp/rust-backend/standalone/ccquota`, run `serve` from `/tmp/rust-backend/standalone` (`CCQUOTA_PUBLIC_DIR` unset) on port 2: `GET /`, `/weather/manifest.json`, `/weather/wx.js` return 200 from embedded fallback; `/weather/README.md` returns 404.
    6. `SIGINT` to both servers: both exit 0 within 2 s.
  - **Artifacts:** `/tmp/rust-backend/` (sandbox config/cache/state, standalone binary, server logs; never in repo, never staged).

**Approach**
- Phase 1 (`T1`): create `Cargo.toml`, `Cargo.lock`, `src/lib.rs` (stubbed modules for disjoint parallel work), `src/{paths,types,credentials}.rs` (with credential/Keychain unit tests), and `.gitignore` (`target/`).
- Phase 2 (`T2`, `T3`, `T5` in parallel, all depending only on `T1`): `T2` builds `src/{usage,fit}.rs` + `tests/{usage,fit}.rs`; `T3` builds `src/statusline.rs` + `tests/statusline.rs`; `T5` builds `src/{cost,update,assets}.rs` (with `assets` unit tests) + `tests/{cost,update}.rs`.
- Phase 3 (`T4`, depends on `T2`, `T3`): build `src/poller.rs` wiring `usage`, `fit`, `statusline`, and `credentials`, plus `tests/{account,poller}.rs`.
- Phase 4 (`T6`–`T7`): `T6` (depends on `T4`, `T5`) builds `src/{server,cli,main}.rs` + `tests/{server,cli}.rs`; `T7` (depends on `T6`) deletes `bin/ccquota.js`, `src/*.js`, and retired JS backend tests, trims `test/weather-assets.test.js` to pure asset checks, updates `package.json` and `README.md`, and runs `cargo test`, `cargo clippy`, and `npm test`.
- Phase 5 (`T8`–`T12`): merge `main`, comment cleanup, full Verification + E2E, final user sign-off, archive.

**Relevant files**
- `Cargo.toml`, `Cargo.lock` — root crate (`ccusageviz` v0.1.0, `ccquota` bin/lib, pinned deps).
- `src/lib.rs`, `src/main.rs` — 12-module crate root; binary entry calling `cli::run`.
- `src/paths.rs` — `Env` (incl. `cwd`), direct XDG/Claude dirs, `settled_path`, `sha256_prefix`.
- `src/types.rs` — shared wire/time foundation (`PublicError`, `public_message`, `Report*`, `ROUNDING`, `format_iso_ms`/`parse_iso_ms`).
- `src/credentials.rs` — read-only `.credentials.json`, macOS `/usr/bin/security` fallback (+ Keychain unit tests), `account_key`/`poll_account_key`.
- `src/usage.rs` — OAuth fetch, error classification, thresholds (`WindowThresholds`), `normalize`, `with_report`/`with_held`/`report_conflicts`.
- `src/fit.rs` — burn-rate fit (`run_start`, `fit_key`).
- `src/statusline.rs` — sync hook, mark/status-line report filing (`record_reading`), stdout formatting, symlink-safe `ensure_status_line`.
- `src/poller.rs` — `QuotaPoller`, request floor (`last-request` lock), `backoff-<account>.json`, 14,400 JSONL history, status-line report watcher.
- `src/cost.rs` — `CostBridge` single-flight stale-while-revalidate `ccusage` cache.
- `src/update.rs` — git `public/` follower (`follow`, `GitVersion`).
- `src/assets.rs` — `AssetStore` hybrid asset mode (POSIX `nlink == 1` + `rust-embed` fallback) + unit tests.
- `src/server.rs` — Axum loopback HTTP/SSE server, pre-routing `Host`/`Origin`/CSP/method guards, manifest reload.
- `src/cli.rs` — arg parsing, `json`/`watch`/`serve`/`statusline`, formatting, exit codes (`cli::run`).
- `tests/{account,usage,fit,statusline,poller,cost,update,server,cli}.rs` — Rust unit & integration suite.
- `bin/ccquota.js`, `src/*.js`, `test/{account,fit,update}.test.js`, `test/sandbox.js` — deleted in `T7`.
- `test/weather-assets.test.js` — trimmed to pure cove assets checks (server tests move to `tests/server.rs`).
- `package.json` — frontend/asset scripts only (`bin`/`start`/`check` removed).
- `README.md` — Rust updates for `Run`, `Staying on the newest commit`, `Layout`.
- `.gitignore` — add `target/`.
- `public/**`, `tools/{build-weather,zones}.mjs`, `test/{build-weather,weather-place}.test.js` — untouched (verified unchanged).
