## Board: Rewrite ccquota CLI and Backend in Rust

Status legend: `[ ]` pending · `[x]` done. Each row's work is committed before its flip, and the flip follows in its own commit — both by the row's owner where its role is ungated, by that owner's critic on APPROVE where the `Critics:` line arms it. A `user` row has no work: the planner alone flips it.
Critics: plan=4 impl=1 guide=2
Integration: main

### Phase 1: Crate Scaffold & Core Foundation
| ID | Agent | Task | Depends on | Status |
|----|-------|------|------------|--------|
| T0 | user | launch: open impl1, impl1-crit1, impl2, impl2-crit1, impl3, impl3-crit1, impl4, impl4-crit1, guide, guide-crit1, guide-crit2 | — | [x] |
| T1 | impl1 | Scaffold root Cargo crate (`Cargo.toml` for `ccusageviz` v0.1.0, edition `2021`, `ccquota` lib/bin, pinned deps, `Cargo.lock`), add `target/` to `.gitignore`, create `src/lib.rs` (declaring all 12 modules with stubbed files for `usage`, `fit`, `statusline`, `poller`, `cost`, `update`, `assets`, `server`, `cli`, and `src/main.rs`), and implement `src/paths.rs` (`Env` incl. `cwd`, direct XDG/Claude dirs, `settled_path`, `sha256_prefix`), `src/types.rs` (`ROUNDING`, `PublicError`/`public_message`, `format_iso_ms`/`parse_iso_ms`, `Report`/`ReportLimits`/`ReportLimit`), and `src/credentials.rs` (`Credentials`, `CredentialsError`, `redact`, `credentials_path`, `read_credentials` with macOS `/usr/bin/security` fallback, `account_key`, `poll_account_key`) with unit tests (incl. macOS Keychain exit-51/missing mapping). | — | [x] |

### Phase 2: Core Domain & Support Subsystems
| ID | Agent | Task | Depends on | Status |
|----|-------|------|------------|--------|
| T2 | impl1 | Implement `src/usage.rs` (`UsageError`, `LimitState`, `LimitReading`, `PlanInfo`, `WindowThresholds`, `ResolvedThresholds`, `ExtraUsage`, `Quota`, `seconds_until`, `normalize`, `empty_quota`, `with_report`, `report_conflicts`, `with_held`, `fetch_usage`, `get_quota`, `CCQUOTA_RAW=1`) and `src/fit.rs` (`HISTORY_CAPACITY`, `HISTORY_KEPT`, `HISTORY_KEYS`, `Sample`, `Point`, `FitResult`, `run_start`, `fit_key` with exact DP BIC segmentation, `half_step` deadband, `1/12` variance floor, ETA & uncertainty), plus `tests/usage.rs` and `tests/fit.rs` (porting `test/fit.test.js` + `<2000 ms` perf test). | T1 | [x] |
| T3 | impl2 | Implement `src/statusline.rs` (`FRESH_MS`, `StatusLineOutcome`, `EnsureResult`, `report_prefix`, `report_path`, `read_report`, `record_reading`, `run_statusline`, `ensure_status_line`, `stable_exe`, legacy Node + native `is_ours`/`feeds_ours`, symlink-safe CAS `settings.json` write, `XDG_STATE_HOME` + legacy cache removal memory, integer mark formatting), plus `src/statusline.rs` unit tests and `tests/statusline.rs`. | T1 | [x] |
| T5 | impl3 | Implement `src/cost.rs` (`ModelCost`, `CostPayload`, `CostBridge` with 5-min TTL single-flight stale-while-revalidate `ccusage` bridge, 20 s timeout, 32 MiB cap, `SIGTERM` shutdown), `src/update.rs` (`GitVersion`, `UpdateConfig`, `UpdateHandle`, `follow` with non-interactive `git fetch`/`git merge --ff-only`, process-group kill, URL redaction, `Cargo.toml`/`Cargo.lock`/`src`/`public`/`manifest.json` hashing), and `src/assets.rs` (`WEATHER_EMPTY`, `AssetSource`, `AssetError`, `AssetResponse`, `resolve_public_dir`, `AssetStore` with hybrid disk-first POSIX `nlink == 1` hardening, strict `WEATHER_EMPTY` degradation, `reload_manifest`, and `rust-embed` fallback), plus unit tests in `src/{update,assets}.rs` and `tests/{cost,update}.rs`. | T1 | [x] |

### Phase 3: Poller & Report Ingestion
| ID | Agent | Task | Depends on | Status |
|----|-------|------|------------|--------|
| T4 | impl1 | Implement `src/poller.rs` (`DEFAULT_INTERVAL_MS`, `QuotaSnapshot`, `HistorySpan`, `HistoryPayload`, `PollerEvent`, `QuotaFetcher`, `HttpQuotaFetcher`, `PollerConfig`, `QuotaPoller` with 120 s ±10% jitter, cross-process `last-request` lock floor + 5 s stale reap, `backoff-<account>.json`, 14,400-sample JSONL history & compaction, status-line report watcher + `arm_cover_end` + 8-day sweep, `follow_account`, `EAUTH` single retry), plus `tests/account.rs` (porting `test/account.test.js`) and `tests/poller.rs`. | T2, T3 | [x] |

### Phase 4: Server, CLI, JS Backend Retirement & Docs
| ID | Agent | Task | Depends on | Status |
|----|-------|------|------------|--------|
| T6 | impl3 | Implement `src/server.rs` (`ServerConfig`, `QuotaServerHandle`, `build_router`, `serve` with pre-routing loopback `Host`/`Origin` → 403 and `GET`/`HEAD` → 405 guards, explicit `HEAD /api/stream` → 405, exact CSP & security headers, `/healthz`, `/api/quota`, `/api/history` + `?span=`, `/api/cost`, `/api/stream` SSE 15 s ping + `event: version`, manifest live-reload hook, `git_root = None` in embedded mode, graceful `SIGINT`/`SIGTERM` shutdown) and `src/cli.rs` + `src/main.rs` (`cli::run` with sync fast-path for `Help`/`statusline`/`statusline install`, Tokio for `json`/`watch`/`serve`, `watch` loopback `.no_proxy()` SSE piggyback + poller fallback, exact CLI formatting & exit codes), plus `tests/server.rs` and `tests/cli.rs`. | T4, T5 | [x] |
| T7 | impl3 | Retire Node.js backend (`bin/ccquota.js`, `src/*.js`, `test/{account,fit,update}.test.js`, `test/sandbox.js`), trim `test/weather-assets.test.js` to pure `public/weather/` asset-integrity checks, narrow `package.json` to dev/frontend scripts only, update `README.md` (`Run`, `Staying on the newest commit`, `Layout`) for Rust, and verify `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `npm test` pass cleanly. | T6 | [ ] |

### Finalize
| ID | Agent | Task | Depends on | Status |
|----|-------|------|------------|--------|
| T8 | impl4 | Merge from the integration branch: the moment deps clear — no gate — merge `main` (the `Integration:` line's branch) into `feature/rust-backend`, resolving conflicts with best judgment. An extra merge loop appends fresh rows — this one never re-runs. Protocol: `madev:impl` Finalization. | T1, T2, T3, T4, T5, T6, T7 | [ ] |
| T9 | impl4 | Compact-comments pass over the touched files per the session's coding standards: default none, one line each, no history or rationale; light touch-ups, no behavior change; remove resolved MADEV (and AGY / CLAUDE) notes; commit. | T8 | [ ] |
| T10 | impl4 | Run the PLAN's Verification on the merged + tidied state, E2E included (`cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo build --release`, `npm test`, and the `/tmp/rust-backend/` E2E run — preflight first, then run unattended when it fits). On failure or preflight no-go, report to the planner and wait for the routed fix — never self-fix, never free up resources; loop until clean. | T9 | [ ] |
| T11 | user | closure: archive now, or an extra merge loop first? (ask C1) Flipped on the user's "archive" once every review-page piece is ticked, or on "archive anyway". | T10 | [ ] |
| T12 | impl4 | Archive once T11 is flipped: run `macoord review-status` first and stop on a non-zero count unless the planner's chat names "archive anyway"; stop on a failed fast-forward check unless the planner's chat names "archive, hand merge"; report any feature MADEV (or AGY / CLAUDE) note still found; archive this feature's in-flight seeds, or the run itself, into `archived/`; `git rm` the plan files (`[archive]`), `rm` the ask file, `macoord cleanup`. Never flipped: archival deletes the board. Protocol: `madev:impl` Finalization. | T11 | [ ] |

**Dependency graph**

```mermaid
graph TD
  T0[T0 · user · launch]
  T1[T1 · impl1 · scaffold & foundation] --> T2[T2 · impl1 · usage & fit]
  T1 --> T3[T3 · impl2 · statusline]
  T1 --> T5[T5 · impl3 · cost, update & assets]
  T2 --> T4[T4 · impl1 · poller]
  T3 --> T4
  T4 --> T6[T6 · impl3 · server & cli]
  T5 --> T6
  T6 --> T7[T7 · impl3 · retire JS & docs]
  T1 --> T8[T8 · impl4 · merge]
  T2 --> T8
  T3 --> T8
  T4 --> T8
  T5 --> T8
  T6 --> T8
  T7 --> T8
  T8 --> T9[T9 · impl4 · compact-comments]
  T9 --> T10[T10 · impl4 · verify & E2E]
  T10 --> T11[T11 · user · closure]
  T11 --> T12[T12 · impl4 · archive]
```

**Launch order** — the sessions `T0` names; open every one not yet open, at once; blocked ones idle on `wait-for`.
- `impl1` — entry T1 (—) · `impl1-crit1`
- `impl2` — entry T3 (waits on T1) · `impl2-crit1`
- `impl3` — entry T5 (waits on T1) · `impl3-crit1`
- `impl4` — entry T8 (waits on T1–T7) · `impl4-crit1`
- `guide` — no rows · `guide-crit1`, `guide-crit2`
