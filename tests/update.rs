use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ccquota::update::{
    fast_forward, follow, version_of, FastForwardOutcome, GitVersion, UpdateConfig,
};

struct RepoHarness {
    _tmp: tempfile::TempDir,
    gitconfig: PathBuf,
    here: PathBuf,
    there: PathBuf,
}

impl RepoHarness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let gitconfig = tmp.path().join("gitconfig");
        std::fs::write(
            &gitconfig,
            "[user]\n\tname = test\n\temail = test@example.invalid\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n[advice]\n\tdetachedHead = false\n",
        )
        .unwrap();

        let origin = tmp.path().join("origin.git");
        let there = tmp.path().join("there");
        let here = tmp.path().join("here");

        run_git_sync(tmp.path(), &gitconfig, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        run_git_sync(tmp.path(), &gitconfig, &["init", "-q", there.to_str().unwrap()]);

        put_files(
            &there,
            &[
                ("Cargo.toml", "[package]\nname = \"ccusageviz\"\nversion = \"0.1.0\"\n"),
                ("Cargo.lock", "# lock v1\n"),
                ("src/lib.rs", "pub const A: i32 = 1;\n"),
                ("public/index.html", "<p>one</p>\n"),
                ("public/weather/manifest.json", "{\"files\":{}}\n"),
                ("README.md", "one\n"),
            ],
        );
        run_git_sync(&there, &gitconfig, &["add", "-A"]);
        run_git_sync(&there, &gitconfig, &["commit", "-qm", "one"]);
        run_git_sync(
            &there,
            &gitconfig,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        run_git_sync(&there, &gitconfig, &["push", "-q", "-u", "origin", "main"]);
        run_git_sync(
            tmp.path(),
            &gitconfig,
            &["clone", "-q", origin.to_str().unwrap(), here.to_str().unwrap()],
        );

        // Configure test author locally on both clones so `git merge` inside `here` never depends on global config.
        for repo in [&there, &here] {
            run_git_sync(repo, &gitconfig, &["config", "user.name", "test"]);
            run_git_sync(
                repo,
                &gitconfig,
                &["config", "user.email", "test@example.invalid"],
            );
            run_git_sync(repo, &gitconfig, &["config", "commit.gpgsign", "false"]);
        }

        Self {
            _tmp: tmp,
            gitconfig,
            here,
            there,
        }
    }

    fn git_here(&self, args: &[&str]) -> String {
        run_git_sync(&self.here, &self.gitconfig, args)
    }

    fn head(&self) -> String {
        self.git_here(&["rev-parse", "HEAD"])
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.here.join(rel)).unwrap()
    }

    fn push(&self, files: &[(&str, &str)]) -> String {
        run_git_sync(&self.there, &self.gitconfig, &["pull", "-q", "--ff-only"]);
        put_files(&self.there, files);
        run_git_sync(&self.there, &self.gitconfig, &["add", "-A"]);
        run_git_sync(&self.there, &self.gitconfig, &["commit", "-qm", "next"]);
        let sha = run_git_sync(&self.there, &self.gitconfig, &["rev-parse", "HEAD"]);
        run_git_sync(&self.there, &self.gitconfig, &["push", "-q"]);
        sha
    }

    fn upstream(&self, files: &[(&str, &str)]) -> String {
        let sha = self.push(files);
        self.git_here(&["fetch", "-q"]);
        sha
    }

    fn local(&self, files: &[(&str, &str)]) -> String {
        put_files(&self.here, files);
        self.git_here(&["add", "-A"]);
        self.git_here(&["commit", "-qm", "next"]);
        self.head()
    }
}

fn put_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, content).unwrap();
    }
}

fn run_git_sync(cwd: &Path, gitconfig: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", gitconfig)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_CEILING_DIRECTORIES")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

async fn wait_until(mut cond: impl FnMut() -> bool, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn clean_checkout_behind_upstream_fast_forwards_and_then_reports_current() {
    let r = RepoHarness::new();
    let from = r.head();
    let to = r.upstream(&[("public/index.html", "<p>two</p>\n")]);
    assert_eq!(
        fast_forward(&r.here).await,
        FastForwardOutcome::Moved {
            from,
            to: to.clone(),
            count: 1,
            upstream: "origin/main".to_string(),
        }
    );
    assert_eq!(r.head(), to);
    assert_eq!(r.read("public/index.html"), "<p>two</p>\n");
    assert_eq!(
        fast_forward(&r.here).await,
        FastForwardOutcome::Current {
            upstream: "origin/main".to_string()
        }
    );
}

#[tokio::test]
async fn uncommitted_changes_and_conflicting_untracked_files_are_never_overwritten() {
    let r = RepoHarness::new();
    let from = r.head();
    put_files(&r.here, &[("src/lib.rs", "pub const A: i32 = 2; // mine\n")]);
    r.upstream(&[("public/index.html", "<p>two</p>\n")]);

    assert_eq!(
        fast_forward(&r.here).await,
        FastForwardOutcome::Dirty {
            upstream: "origin/main".to_string(),
            count: 1,
        }
    );
    r.git_here(&["add", "src/lib.rs"]);
    assert_eq!(
        fast_forward(&r.here).await,
        FastForwardOutcome::Dirty {
            upstream: "origin/main".to_string(),
            count: 1,
        }
    );
    assert_eq!(r.head(), from);
    assert_eq!(r.read("src/lib.rs"), "pub const A: i32 = 2; // mine\n");

    // Untracked files do not block unless upstream writes the same path.
    r.git_here(&["checkout", "-q", "HEAD", "--", "src/lib.rs"]);
    put_files(
        &r.here,
        &[("notes.txt", "mine\n"), ("public/new.html", "mine\n")],
    );
    r.upstream(&[("public/new.html", "theirs\n")]);

    match fast_forward(&r.here).await {
        FastForwardOutcome::Failed { detail, .. } => {
            assert!(detail.contains("untracked"), "unexpected detail: {detail}");
        }
        other => panic!("expected Failed on untracked conflict, got {other:?}"),
    }
    assert_eq!(r.read("public/new.html"), "mine\n");
    assert_eq!(r.head(), from);

    std::fs::remove_file(r.here.join("public/new.html")).unwrap();
    assert!(matches!(
        fast_forward(&r.here).await,
        FastForwardOutcome::Moved { .. }
    ));
    assert_eq!(r.read("notes.txt"), "mine\n");
}

#[tokio::test]
async fn ahead_diverged_no_upstream_and_detached_states_leave_checkout_untouched() {
    let r = RepoHarness::new();
    let mine = r.local(&[("README.md", "mine\n")]);
    assert_eq!(
        fast_forward(&r.here).await,
        FastForwardOutcome::Ahead {
            upstream: "origin/main".to_string()
        }
    );

    r.upstream(&[("README.md", "theirs\n")]);
    assert_eq!(
        fast_forward(&r.here).await,
        FastForwardOutcome::Diverged {
            upstream: "origin/main".to_string()
        }
    );
    assert_eq!(r.head(), mine);
    assert_eq!(r.read("README.md"), "mine\n");

    r.git_here(&["checkout", "-q", "-b", "side"]);
    assert_eq!(
        fast_forward(&r.here).await,
        FastForwardOutcome::NoUpstream {
            branch: "side".to_string()
        }
    );

    r.git_here(&["checkout", "-q", "--detach"]);
    assert_eq!(fast_forward(&r.here).await, FastForwardOutcome::Detached);
}

#[tokio::test]
async fn version_of_separates_page_server_and_manifest_hashes_and_ignores_other_paths() {
    let r = RepoHarness::new();
    let v1 = version_of(&r.here).await.unwrap();
    assert_eq!(v1.page.as_deref().map(str::len), Some(40));
    assert_eq!(v1.manifest.as_deref().map(str::len), Some(40));
    assert_eq!(v1.server.len(), 16);

    r.local(&[("README.md", "two\n")]);
    assert_eq!(version_of(&r.here).await.unwrap(), v1);

    r.local(&[("public/index.html", "<p>two</p>\n")]);
    let v2 = version_of(&r.here).await.unwrap();
    assert_ne!(v2.page, v1.page);
    assert_eq!(v2.server, v1.server);
    assert_eq!(v2.manifest, v1.manifest);

    for file in ["Cargo.toml", "Cargo.lock", "src/lib.rs"] {
        let was = version_of(&r.here).await.unwrap();
        let next_body = format!("{}\n// bump\n", r.read(file));
        r.local(&[(file, &next_body)]);
        let now = version_of(&r.here).await.unwrap();
        assert_ne!(now.server, was.server, "{file} must change server hash");
        assert_eq!(now.page, was.page, "{file} must not change page hash");
        assert_eq!(
            now.manifest, was.manifest,
            "{file} must not change manifest hash"
        );
    }

    let was = version_of(&r.here).await.unwrap();
    r.local(&[(
        "public/weather/manifest.json",
        "{\"files\":{\"a/b.webp\":{}}}\n",
    )]);
    let now = version_of(&r.here).await.unwrap();
    assert_ne!(now.manifest, was.manifest);
    assert_ne!(now.page, was.page);
    assert_eq!(now.server, was.server);

    put_files(
        &r.here,
        &[
            ("src/lib.rs", "pub const A: i32 = 99;\n"),
            ("public/index.html", "dirty"),
        ],
    );
    assert_eq!(version_of(&r.here).await.unwrap(), now);
}

#[tokio::test]
async fn follow_fetches_notifies_on_version_deduplicates_standing_logs_and_rejects_non_roots() {
    let r = RepoHarness::new();
    let seen: Arc<Mutex<Vec<(GitVersion, GitVersion)>>> = Arc::new(Mutex::new(Vec::new()));
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let plain = tempfile::tempdir().unwrap();
    let noop_log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_| {});
    assert!(
        follow(
            UpdateConfig {
                root: plain.path().to_path_buf(),
                fetch_ms: 0,
                check_ms: 40,
            },
            |_, _| {},
            Arc::clone(&noop_log),
        )
        .await
        .is_none()
    );
    assert!(
        follow(
            UpdateConfig {
                root: r.here.join("src"),
                fetch_ms: 0,
                check_ms: 40,
            },
            |_, _| {},
            Arc::clone(&noop_log),
        )
        .await
        .is_none()
    );

    let seen_cb = Arc::clone(&seen);
    let lines_cb = Arc::clone(&lines);
    let handle = follow(
        UpdateConfig {
            root: r.here.clone(),
            fetch_ms: 0,
            check_ms: 40,
        },
        move |next, prev| {
            seen_cb.lock().unwrap().push((next, prev));
        },
        Arc::new(move |msg: &str| {
            lines_cb.lock().unwrap().push(msg.to_string());
        }),
    )
    .await
    .expect("follow root checkout");

    assert_eq!(handle.upstream.as_deref(), Some("origin/main"));
    let v0 = handle.version().unwrap();

    let to = r.push(&[("public/index.html", "<p>two</p>\n")]);
    wait_until(|| seen.lock().unwrap().len() == 1, "first upstream pull").await;
    assert_eq!(r.head(), to);
    {
        let ev = &seen.lock().unwrap()[0];
        assert_eq!(ev.1, v0);
        assert_ne!(ev.0.page, v0.page);
        assert_eq!(ev.0.server, v0.server);
    }
    assert!(lines
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.starts_with("pulled 1 new commit from origin/main (")));

    r.local(&[("src/lib.rs", "pub const A: i32 = 3;\n")]);
    wait_until(|| seen.lock().unwrap().len() == 2, "local server commit").await;
    {
        let ev = &seen.lock().unwrap()[1];
        assert_ne!(ev.0.server, ev.1.server);
        assert_eq!(ev.0.page, ev.1.page);
    }

    r.push(&[("README.md", "theirs\n")]);
    wait_until(
        || {
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("diverged"))
        },
        "diverged log",
    )
    .await;
    assert_eq!(r.read("src/lib.rs"), "pub const A: i32 = 3;\n");
    r.git_here(&["pull", "-q", "--no-rebase", "--no-edit"]);
    r.git_here(&["push", "-q"]);

    put_files(&r.here, &[("src/lib.rs", "pub const A: i32 = 4; // dirty\n")]);
    r.push(&[("README.md", "two\n")]);
    wait_until(
        || {
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("uncommitted"))
        },
        "first dirty log",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        lines
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains("uncommitted"))
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            "origin/main has 1 new commit; not pulled while this checkout has uncommitted changes"
                .to_string()
        ]
    );

    r.push(&[("README.md", "three\n")]);
    wait_until(
        || {
            lines
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.contains("uncommitted"))
                .count()
                == 2
        },
        "second dirty log with 2 commits",
    )
    .await;
    assert_eq!(r.read("src/lib.rs"), "pub const A: i32 = 4; // dirty\n");
    assert_eq!(seen.lock().unwrap().len(), 2);

    handle.stop().await;
}

#[tokio::test]
async fn failed_fetch_logs_once_and_strips_embedded_url_credentials() {
    let r = RepoHarness::new();
    let missing_repo = r.here.parent().unwrap().join("nowhere.git");
    r.git_here(&[
        "remote",
        "set-url",
        "origin",
        missing_repo.to_str().unwrap(),
    ]);

    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let lines_cb = Arc::clone(&lines);
    let handle = follow(
        UpdateConfig {
            root: r.here.clone(),
            fetch_ms: 0,
            check_ms: 30,
        },
        |_, _| panic!("version must not change on failed fetch"),
        Arc::new(move |msg: &str| {
            lines_cb.lock().unwrap().push(msg.to_string());
        }),
    )
    .await
    .unwrap();

    wait_until(|| !lines.lock().unwrap().is_empty(), "failed fetch log").await;
    tokio::time::sleep(Duration::from_millis(220)).await;
    handle.stop().await;

    let logged = lines.lock().unwrap().clone();
    assert_eq!(logged.len(), 1, "expected deduped log, got {logged:?}");
    assert!(logged[0].starts_with("could not fetch: "), "{}", logged[0]);

    r.git_here(&[
        "remote",
        "set-url",
        "origin",
        "http://user:super_secret_token@127.0.0.1:1/nowhere.git",
    ]);
    let cred_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cred_cb = Arc::clone(&cred_lines);
    let cred_handle = follow(
        UpdateConfig {
            root: r.here.clone(),
            fetch_ms: 0,
            check_ms: 30,
        },
        |_, _| panic!("version must not change on failed fetch"),
        Arc::new(move |msg: &str| {
            cred_cb.lock().unwrap().push(msg.to_string());
        }),
    )
    .await
    .unwrap();

    wait_until(
        || !cred_lines.lock().unwrap().is_empty(),
        "credential-redacted fetch log",
    )
    .await;
    cred_handle.stop().await;

    let cred_logged = cred_lines.lock().unwrap().clone();
    assert!(cred_logged[0].contains("http://127.0.0.1:1/nowhere.git"));
    for entry in &cred_logged {
        assert!(
            !entry.contains("super_secret_token") && !entry.contains("user:"),
            "URL credentials leaked in log: {entry}"
        );
    }
}
