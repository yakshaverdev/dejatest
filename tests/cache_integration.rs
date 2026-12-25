#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

const GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("dejatest-int-{label}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Ensures spawned test children are always killed and reaped on panic.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take_stderr(&mut self) -> std::process::ChildStderr {
        self.0
            .as_mut()
            .expect("child active")
            .stderr
            .take()
            .expect("stderr piped")
    }

    fn wait_with_output(mut self) -> Output {
        self.0
            .take()
            .expect("child active")
            .wait_with_output()
            .unwrap()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn dejatest_bin() -> &'static str {
    env!("CARGO_BIN_EXE_dejatest")
}

fn apply_isolated_git_env(cmd: &mut Command) {
    for var in GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir());
}

fn run_git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    apply_isolated_git_env(&mut cmd);
    let out = cmd
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn spawn_dejatest(cwd: &Path, args: &[&str]) -> ChildGuard {
    spawn_dejatest_with_env(cwd, args, &[])
}

fn spawn_dejatest_with_env(cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> ChildGuard {
    let mut cmd = Command::new(dejatest_bin());
    apply_isolated_git_env(&mut cmd);
    cmd.env_remove("DEJATEST_ACTIVE")
        .env_remove("DEJATEST_FRESH")
        .env_remove("DEJATEST_DISABLE")
        .env_remove("DEJATEST_VERBOSE");
    for var in dejatest::key::DEFAULT_ENV_VARS {
        cmd.env_remove(var);
    }
    for (k, _) in std::env::vars_os() {
        let s = k.to_string_lossy();
        if s.starts_with("DATASETS_")
            || s.starts_with("DEJATEST_REMOTE_")
            || s.starts_with("DEJATEST_S3_")
            || s == "LOCAL_ONLY_VAR"
            || s == "DB_URL"
        {
            cmd.env_remove(k);
        }
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let child = cmd
        .args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ChildGuard::new(child)
}

fn run_dejatest(cwd: &Path, args: &[&str]) -> Output {
    spawn_dejatest(cwd, args).wait_with_output()
}

fn run_dejatest_with_env(cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    spawn_dejatest_with_env(cwd, args, extra_env).wait_with_output()
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(path.exists(), "timed out waiting for {}", path.display());
}

fn line_count(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

fn init_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-q"]);
    fs::write(repo.join("app.txt"), "v1\n").unwrap();
    run_git(&repo, &["add", "app.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);
    repo
}

#[test]
fn cache_cli_lifecycle() {
    let tmp = TempDir::new("lifecycle");
    let repo = init_repo(&tmp.0);
    let counter = tmp.0.join("count.log");
    let script = format!(
        "echo x >> '{}'; printf 'val:%s\\n' \"$(cat app.txt)\"; printf 'err-line\\n' >&2",
        counter.display()
    );

    // 1. Miss runs command with zero extra noise on stderr.
    let miss = run_dejatest(&repo, &["--", "sh", "-c", &script]);
    assert_eq!(miss.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&miss.stdout), "val:v1\n");
    assert_eq!(String::from_utf8_lossy(&miss.stderr), "err-line\n");
    assert_eq!(line_count(&counter), 1);

    // 2. Repeat run hits cache: replays stdout + stderr, prints footer at end, skips execution.
    let hit = run_dejatest(&repo, &["--", "sh", "-c", &script]);
    assert_eq!(hit.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&hit.stdout), "val:v1\n");
    let hit_err = String::from_utf8_lossy(&hit.stderr);
    assert!(hit_err.starts_with("err-line\n"), "stderr={hit_err:?}");
    let last_err_line = hit_err.lines().last().unwrap_or("");
    assert!(
        last_err_line.starts_with("dejatest: cached (tree ") && last_err_line.ends_with("exit 0)"),
        "footer must be last stderr line: stderr={hit_err:?}"
    );
    assert_eq!(line_count(&counter), 1);

    // Unterminated stderr replay separates the footer onto its own line.
    let no_nl_cmd = ["sh", "-c", "printf 'partial-err' >&2"];
    assert_eq!(
        run_dejatest(&repo, &["--", no_nl_cmd[0], no_nl_cmd[1], no_nl_cmd[2]])
            .status
            .code(),
        Some(0)
    );
    let no_nl_hit = run_dejatest(&repo, &["--", no_nl_cmd[0], no_nl_cmd[1], no_nl_cmd[2]]);
    let no_nl_err = String::from_utf8_lossy(&no_nl_hit.stderr);
    assert!(
        no_nl_err.starts_with("partial-err\ndejatest: cached (tree "),
        "stderr={no_nl_err:?}"
    );

    // 3. Tracked edit and untracked file miss; reverting hits original entry.
    fs::write(repo.join("app.txt"), "v2\n").unwrap();
    let edited = run_dejatest(&repo, &["--", "sh", "-c", &script]);
    assert_eq!(String::from_utf8_lossy(&edited.stdout), "val:v2\n");
    assert_eq!(line_count(&counter), 2);

    fs::write(repo.join("extra.txt"), "untracked\n").unwrap();
    assert_eq!(
        run_dejatest(&repo, &["--", "sh", "-c", &script])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(line_count(&counter), 3);

    fs::remove_file(repo.join("extra.txt")).unwrap();
    fs::write(repo.join("app.txt"), "v1\n").unwrap();
    let reverted = run_dejatest(&repo, &["--", "sh", "-c", &script]);
    assert_eq!(String::from_utf8_lossy(&reverted.stdout), "val:v1\n");
    assert!(String::from_utf8_lossy(&reverted.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(&counter), 3);

    // 4. Failures are never cached; passing runs cache, and `--fresh` replaces or clears them.
    let fail_flag = tmp.0.join("should_fail");
    fs::write(&fail_flag, "1").unwrap();
    let flaky_script = format!(
        "echo x >> '{}'; if [ -f '{}' ]; then echo boom >&2; exit 7; else echo ok; fi",
        counter.display(),
        fail_flag.display()
    );
    assert_eq!(
        run_dejatest(&repo, &["--", "sh", "-c", &flaky_script])
            .status
            .code(),
        Some(7)
    );
    assert_eq!(line_count(&counter), 4);

    let repeat_fail = run_dejatest(&repo, &["--", "sh", "-c", &flaky_script]);
    assert_eq!(repeat_fail.status.code(), Some(7));
    let repeat_fail_err = String::from_utf8_lossy(&repeat_fail.stderr);
    assert!(!repeat_fail_err.contains("dejatest: cached"));
    assert!(repeat_fail_err.contains("boom\n"));
    assert_eq!(line_count(&counter), 5);

    fs::remove_file(&fail_flag).unwrap();
    let passed = run_dejatest(&repo, &["--", "sh", "-c", &flaky_script]);
    assert_eq!(passed.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&passed.stdout), "ok\n");
    assert_eq!(line_count(&counter), 6);

    let cached_pass = run_dejatest(&repo, &["--", "sh", "-c", &flaky_script]);
    assert_eq!(cached_pass.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&cached_pass.stdout), "ok\n");
    assert!(String::from_utf8_lossy(&cached_pass.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(&counter), 6);

    // A `--fresh` failure invalidates the previously cached pass.
    fs::write(&fail_flag, "1").unwrap();
    assert_eq!(
        run_dejatest(&repo, &["--fresh", "--", "sh", "-c", &flaky_script])
            .status
            .code(),
        Some(7)
    );
    assert_eq!(line_count(&counter), 7);
    fs::remove_file(&fail_flag).unwrap();
    let after_fresh_fail = run_dejatest(&repo, &["--", "sh", "-c", &flaky_script]);
    assert_eq!(after_fresh_fail.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&after_fresh_fail.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(&counter), 8);

    assert_dirty_and_fallback(&tmp.0, &repo, &counter, &script);
}

fn assert_dirty_and_fallback(root: &Path, repo: &Path, counter: &Path, cached_script: &str) {
    // Mid-run mutation is never stored, and dirty --fresh invalidates prior cached pass.
    let dirty_flag = root.join("make_dirty");
    let dirty_script = format!(
        "echo x >> '{}'; if [ -f '{}' ]; then echo d > gen.txt; echo dirty; else echo clean; fi",
        counter.display(),
        dirty_flag.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&run_dejatest(repo, &["--", "sh", "-c", &dirty_script]).stdout),
        "clean\n"
    );
    assert_eq!(line_count(counter), 9);

    fs::write(&dirty_flag, "1").unwrap();
    assert_eq!(
        String::from_utf8_lossy(
            &run_dejatest(repo, &["--fresh", "--", "sh", "-c", &dirty_script]).stdout
        ),
        "dirty\n"
    );
    fs::remove_file(repo.join("gen.txt")).unwrap();
    fs::remove_file(&dirty_flag).unwrap();

    let after_dirty = run_dejatest(repo, &["--", "sh", "-c", &dirty_script]);
    assert!(!String::from_utf8_lossy(&after_dirty.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(counter), 11);

    // Nested invocation bypasses cache/locking (executes primed inner command again).
    let nested = run_dejatest(
        repo,
        &["--", dejatest_bin(), "--", "sh", "-c", cached_script],
    );
    assert_eq!(nested.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&nested.stdout), "val:v1\n");
    assert_eq!(
        line_count(counter),
        12,
        "nested dejatest must bypass cache and execute inner command"
    );

    // Non-git directory runs uncached cleanly and preserves exit code.
    let outside = run_dejatest(root, &["--", "sh", "-c", "echo bare; exit 5"]);
    assert_eq!(outside.status.code(), Some(5));
    assert_eq!(String::from_utf8_lossy(&outside.stdout), "bare\n");
    assert!(String::from_utf8_lossy(&outside.stderr).contains("running uncached"));

    assert_stats_reset_and_setup(root, repo);

    // Env overrides: `DEJATEST_DISABLE=1` bypasses without overwriting (and wins
    // over `DEJATEST_FRESH=1`); `DEJATEST_FRESH=1` reruns and replaces the entry.
    let env_flag = root.join("env_v2");
    let env_script = format!(
        "echo x >> '{}'; if [ -f '{}' ]; then echo env-v2; else echo env-v1; fi",
        counter.display(),
        env_flag.display()
    );
    assert_eq!(
        run_dejatest(repo, &["--", "sh", "-c", &env_script])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(line_count(counter), 13);

    fs::write(&env_flag, "1").unwrap();
    let disabled = run_dejatest_with_env(
        repo,
        &["--", "sh", "-c", &env_script],
        &[("DEJATEST_DISABLE", "1"), ("DEJATEST_FRESH", "1")],
    );
    assert_eq!(disabled.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&disabled.stdout), "env-v2\n");
    assert_eq!(line_count(counter), 14);

    let still_cached = run_dejatest(repo, &["--", "sh", "-c", &env_script]);
    assert_eq!(still_cached.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&still_cached.stdout), "env-v1\n");
    assert!(String::from_utf8_lossy(&still_cached.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(counter), 14);

    let env_fresh = run_dejatest_with_env(
        repo,
        &["--", "sh", "-c", &env_script],
        &[("DEJATEST_FRESH", "1")],
    );
    assert_eq!(env_fresh.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&env_fresh.stdout), "env-v2\n");
    assert_eq!(line_count(counter), 15);

    fs::remove_file(&env_flag).unwrap();
    let replaced = run_dejatest(repo, &["--", "sh", "-c", &env_script]);
    assert_eq!(replaced.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&replaced.stdout), "env-v2\n");
    assert!(String::from_utf8_lossy(&replaced.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(counter), 15);
}

fn assert_stats_reset_and_setup(root: &Path, repo: &Path) {
    // `dejatest stats` summarizes recorded hits, eligible misses, failed, and dirty runs.
    let stats = run_dejatest(repo, &["stats"]);
    assert_eq!(stats.status.code(), Some(0));
    let stats_out = String::from_utf8_lossy(&stats.stdout);
    // 17 total: 4 hits, 9 eligible misses, 3 failed (1 forced), 1 dirty (forced).
    assert!(
        stats_out.contains("Runs:       17 (4 hits, 9 misses, 30.8% hit rate)"),
        "stats={stats_out}"
    );
    assert!(stats_out.contains("3 failed"), "stats={stats_out}");
    assert!(stats_out.contains("1 dirty"), "stats={stats_out}");
    assert!(stats_out.contains("2 fresh"), "stats={stats_out}");

    // `dejatest stats --reset` clears recorded stats cleanly.
    let reset = run_dejatest(repo, &["stats", "--reset"]);
    assert_eq!(reset.status.code(), Some(0));
    let stats_after_reset = run_dejatest(repo, &["stats"]);
    assert_eq!(
        String::from_utf8_lossy(&stats_after_reset.stdout),
        "No runs recorded for this repository yet.\n"
    );

    // `dejatest stats` outside a git repo exits non-zero cleanly.
    let stats_outside = run_dejatest(root, &["stats"]);
    assert_ne!(stats_outside.status.code(), Some(0));

    // `dejatest setup` prints embedded agent setup instructions even outside a git repo.
    let setup_out = run_dejatest(root, &["setup"]);
    assert_eq!(setup_out.status.code(), Some(0));
    let setup_text = String::from_utf8_lossy(&setup_out.stdout);
    assert!(
        setup_text.contains("Setting up dejatest") && setup_text.contains("DEJATEST_VERBOSE=1"),
        "setup={setup_text}"
    );
}

#[test]
fn worktree_sharing_and_concurrent_locking() {
    let tmp = TempDir::new("worktree");
    let repo = init_repo(&tmp.0);
    let wt = tmp.0.join("wt");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            wt.to_str().unwrap(),
        ],
    );

    // 1. Concurrent identical runs across main repo and linked worktree execute once.
    //    Loop is bounded (<=5s) so a lock regression fails fast instead of hanging CI.
    let counter = tmp.0.join("concurrent.log");
    let started = tmp.0.join("started");
    let release = tmp.0.join("release");
    let script = format!(
        "echo x >> '{}'; touch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 250 ]; do sleep 0.02; i=$((i+1)); done; echo shared:$(cat app.txt)",
        counter.display(),
        started.display(),
        release.display()
    );

    let leader = spawn_dejatest(&repo, &["--", "sh", "-c", &script]);
    wait_for_file(&started);

    let mut first_waiter = spawn_dejatest(&wt, &["--", "sh", "-c", &script]);
    let second_waiter = spawn_dejatest(&wt, &["--", "sh", "-c", &script]);

    let mut first_stderr = BufReader::new(first_waiter.take_stderr());
    let mut notice = String::new();
    first_stderr.read_line(&mut notice).unwrap();
    assert!(
        notice.contains("dejatest: waiting for in-progress run"),
        "expected lock wait notice, got {notice:?}"
    );
    fs::write(&release, "go").unwrap();

    let leader_out = leader.wait_with_output();
    assert_eq!(leader_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&leader_out.stdout), "shared:v1\n");

    let first_out = first_waiter.wait_with_output();
    let mut rest_err = String::new();
    std::io::Read::read_to_string(&mut first_stderr, &mut rest_err).unwrap();
    assert_eq!(first_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&first_out.stdout), "shared:v1\n");
    assert!(rest_err.contains("dejatest: cached"), "stderr={rest_err:?}");

    let second_out = second_waiter.wait_with_output();
    assert_eq!(second_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&second_out.stdout), "shared:v1\n");
    assert!(String::from_utf8_lossy(&second_out.stderr).contains("dejatest: cached"));
    assert_eq!(
        line_count(&counter),
        1,
        "concurrent identical runs must execute once"
    );

    // 2. If a waiter's worktree changes while waiting on the lock, it recomputes
    //    its key and runs against the new code instead of replaying stale output.
    let started_b = tmp.0.join("started_b");
    let release_b = tmp.0.join("release_b");
    let script_b = format!(
        "touch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 250 ]; do sleep 0.02; i=$((i+1)); done; echo seen:$(cat app.txt)",
        started_b.display(),
        release_b.display()
    );

    let hold = spawn_dejatest(&repo, &["--", "sh", "-c", &script_b]);
    wait_for_file(&started_b);

    let mut blocked = spawn_dejatest(&wt, &["--", "sh", "-c", &script_b]);
    let mut blocked_stderr = BufReader::new(blocked.take_stderr());
    let mut wait_line = String::new();
    blocked_stderr.read_line(&mut wait_line).unwrap();
    assert!(wait_line.contains("dejatest: waiting for in-progress run"));

    fs::write(wt.join("app.txt"), "v2-during-wait\n").unwrap();
    fs::write(&release_b, "go").unwrap();

    let hold_out = hold.wait_with_output();
    let blocked_out = blocked.wait_with_output();
    assert_eq!(String::from_utf8_lossy(&hold_out.stdout), "seen:v1\n");
    assert_eq!(
        String::from_utf8_lossy(&blocked_out.stdout),
        "seen:v2-during-wait\n",
        "waiter must recompute key after wait instead of replaying stale v1"
    );
}

#[test]
fn config_env_files_ignore_scope_and_local_config() {
    let tmp = TempDir::new("config");
    let repo = init_repo(&tmp.0);
    let counter = tmp.0.join("count.log");

    fs::create_dir_all(repo.join("backend")).unwrap();
    fs::create_dir_all(repo.join("frontend")).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.join("backend/app.py"), "v1\n").unwrap();
    fs::write(repo.join("frontend/ui.ts"), "ui1\n").unwrap();
    fs::write(repo.join("docs/guide.txt"), "doc1\n").unwrap();
    fs::write(repo.join("README.md"), "readme1\n").unwrap();
    fs::write(
        repo.join(".dejatest.toml"),
        r#"
env = ["DB_URL"]
files = [".env"]
ignore = ["docs/", "**/*.md"]
"#,
    )
    .unwrap();
    fs::write(repo.join(".env"), "SECRET=alpha\n").unwrap();

    let script = format!(
        "echo x >> '{}'; printf 'db=%s env=%s app=%s\\n' \"$DB_URL\" \"$(cat .env)\" \"$(cat backend/app.py)\"",
        counter.display()
    );

    // 1. Extra `env` var in `.dejatest.toml` separates keys; switching back hits.
    let db1 = run_dejatest_with_env(&repo, &["--", "sh", "-c", &script], &[("DB_URL", "one")]);
    assert_eq!(
        String::from_utf8_lossy(&db1.stdout),
        "db=one env=SECRET=alpha app=v1\n"
    );
    let db2 = run_dejatest_with_env(&repo, &["--", "sh", "-c", &script], &[("DB_URL", "two")]);
    assert_eq!(
        String::from_utf8_lossy(&db2.stdout),
        "db=two env=SECRET=alpha app=v1\n"
    );
    assert_eq!(line_count(&counter), 2);

    let db1_hit = run_dejatest_with_env(&repo, &["--", "sh", "-c", &script], &[("DB_URL", "one")]);
    assert!(String::from_utf8_lossy(&db1_hit.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(&counter), 2);

    // 2. Ignored paths (`docs/`, `**/*.md`) do not invalidate the cache.
    fs::write(repo.join("docs/guide.txt"), "doc2\n").unwrap();
    fs::write(repo.join("README.md"), "readme2\n").unwrap();
    let after_docs =
        run_dejatest_with_env(&repo, &["--", "sh", "-c", &script], &[("DB_URL", "one")]);
    assert!(String::from_utf8_lossy(&after_docs.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(&counter), 2);

    // 3. Gitignored file listed in `files` invalidates on edit, and mid-run edits are not cached.
    fs::write(repo.join(".env"), "SECRET=beta\n").unwrap();
    let after_env =
        run_dejatest_with_env(&repo, &["--", "sh", "-c", &script], &[("DB_URL", "one")]);
    assert_eq!(
        String::from_utf8_lossy(&after_env.stdout),
        "db=one env=SECRET=beta app=v1\n"
    );
    assert_eq!(line_count(&counter), 3);

    let mutate_env = format!(
        "echo x >> '{}'; echo 'SECRET=mutated' > .env; echo ran",
        counter.display()
    );
    let mut_run = run_dejatest(&repo, &["--", "sh", "-c", &mutate_env]);
    assert_eq!(String::from_utf8_lossy(&mut_run.stdout), "ran\n");
    fs::write(repo.join(".env"), "SECRET=beta\n").unwrap();
    let after_mut = run_dejatest(&repo, &["--", "sh", "-c", &mutate_env]);
    assert!(!String::from_utf8_lossy(&after_mut.stderr).contains("dejatest: cached"));
    fs::write(repo.join(".env"), "SECRET=beta\n").unwrap();
    assert_eq!(line_count(&counter), 5);

    // 4. `--scope` isolates backend from frontend changes.
    assert_scope_and_pass_only_behavior(&tmp.0, &repo, &counter, &script);
}

fn assert_scope_and_pass_only_behavior(root: &Path, repo: &Path, counter: &Path, script: &str) {
    let scoped1 = run_dejatest_with_env(
        repo,
        &["--scope", "backend", "--", "sh", "-c", script],
        &[("DB_URL", "one")],
    );
    assert_eq!(scoped1.status.code(), Some(0));
    assert_eq!(line_count(counter), 6);

    fs::write(repo.join("frontend/ui.ts"), "ui2\n").unwrap();
    let scoped_hit = run_dejatest_with_env(
        repo,
        &["--scope", "backend", "--", "sh", "-c", script],
        &[("DB_URL", "one")],
    );
    assert!(String::from_utf8_lossy(&scoped_hit.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(counter), 6);

    fs::write(repo.join("backend/app.py"), "v2\n").unwrap();
    let scoped_miss = run_dejatest_with_env(
        repo,
        &["--scope", "backend", "--", "sh", "-c", script],
        &[("DB_URL", "one")],
    );
    assert_eq!(
        String::from_utf8_lossy(&scoped_miss.stdout),
        "db=one env=SECRET=beta app=v2\n"
    );
    assert_eq!(line_count(counter), 7);

    // Nonexistent `--scope` falls back to uncached with a clear diagnostic.
    let bad_scope = run_dejatest(
        repo,
        &["--scope", "missing_dir", "--", "sh", "-c", "echo ok"],
    );
    assert_eq!(bad_scope.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&bad_scope.stderr).contains("does not exist in repository"));

    // Editing an in-repo runner script outside `--scope` still invalidates the cache.
    let runner = repo.join("run.sh");
    fs::write(&runner, "#!/bin/sh\necho runner-v1\n").unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
    let r1 = run_dejatest(repo, &["--scope", "backend", "--", "./run.sh"]);
    assert_eq!(String::from_utf8_lossy(&r1.stdout), "runner-v1\n");
    fs::write(&runner, "#!/bin/sh\necho runner-v2\n").unwrap();
    let r2 = run_dejatest(repo, &["--scope", "backend", "--", "./run.sh"]);
    assert_eq!(String::from_utf8_lossy(&r2.stdout), "runner-v2\n");
    assert!(!String::from_utf8_lossy(&r2.stderr).contains("dejatest: cached"));

    // Modifying `.dejatest.toml` during a scoped run prevents caching.
    let orig_cfg = fs::read_to_string(repo.join(".dejatest.toml")).unwrap();
    let mut_args = [
        "--scope",
        "backend",
        "--",
        "sh",
        "-c",
        "echo '# edited' >> .dejatest.toml; echo mut-cfg",
    ];
    assert_eq!(
        String::from_utf8_lossy(&run_dejatest(repo, &mut_args).stdout),
        "mut-cfg\n"
    );
    fs::write(repo.join(".dejatest.toml"), &orig_cfg).unwrap();
    let after_mut_cfg = run_dejatest(repo, &mut_args);
    assert!(!String::from_utf8_lossy(&after_mut_cfg.stderr).contains("dejatest: cached"));
    fs::write(repo.join(".dejatest.toml"), &orig_cfg).unwrap();

    // Retargeting an intermediate `--scope link/sub` symlink during execution prevents caching.
    fs::create_dir_all(repo.join("base1/sub")).unwrap();
    fs::create_dir_all(repo.join("base2/sub")).unwrap();
    fs::write(repo.join("base1/sub/f"), "ONE\n").unwrap();
    fs::write(repo.join("base2/sub/f"), "TWO\n").unwrap();
    symlink(repo.join("base1"), repo.join("link")).unwrap();
    let retarget = run_dejatest(
        repo,
        &[
            "--scope",
            "link/sub",
            "--",
            "sh",
            "-c",
            "ln -sfn base2 link && cat link/sub/f",
        ],
    );
    assert_eq!(String::from_utf8_lossy(&retarget.stdout), "TWO\n");
    let _ = fs::remove_file(repo.join("link"));
    symlink(repo.join("base1"), repo.join("link")).unwrap();
    let after_retarget = run_dejatest(
        repo,
        &["--scope", "link/sub", "--", "sh", "-c", "cat link/sub/f"],
    );
    assert_eq!(String::from_utf8_lossy(&after_retarget.stdout), "ONE\n");
    assert!(!String::from_utf8_lossy(&after_retarget.stderr).contains("dejatest: cached"));
    // Also verify the exact same command does not replay the dirty TWO output.
    let same_cmd_after = run_dejatest(
        repo,
        &[
            "--scope",
            "link/sub",
            "--",
            "sh",
            "-c",
            "ln -sfn base2 link && cat link/sub/f",
        ],
    );
    assert!(!String::from_utf8_lossy(&same_cmd_after.stderr).contains("dejatest: cached"));
    let _ = fs::remove_file(repo.join("link"));
    let _ = fs::remove_dir_all(repo.join("base1"));
    let _ = fs::remove_dir_all(repo.join("base2"));

    assert_pass_only_and_config_errors(root, repo, counter);
}

fn assert_pass_only_and_config_errors(root: &Path, repo: &Path, counter: &Path) {
    // 5. Non-zero exit codes are never cached, and `--fresh` failure clears prior pass.
    let exit4_flag = root.join("exit4");
    let exit4_script = format!(
        "echo x >> '{}'; if [ -f '{}' ]; then echo usage-err >&2; exit 4; else echo pass; fi",
        counter.display(),
        exit4_flag.display()
    );
    assert_eq!(
        run_dejatest(repo, &["--", "sh", "-c", &exit4_script])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(line_count(counter), 8);

    fs::write(&exit4_flag, "1").unwrap();
    assert_eq!(
        run_dejatest(repo, &["--fresh", "--", "sh", "-c", &exit4_script])
            .status
            .code(),
        Some(4)
    );
    assert_eq!(line_count(counter), 9);

    // Neither the old pass nor the failure is cached now.
    let repeat_exit4 = run_dejatest(repo, &["--verbose", "--", "sh", "-c", &exit4_script]);
    assert_eq!(repeat_exit4.status.code(), Some(4));
    let exit4_err = String::from_utf8_lossy(&repeat_exit4.stderr);
    assert!(!exit4_err.contains("dejatest: cached"));
    assert!(
        exit4_err.contains("dejatest: not cached (exit 4; "),
        "stderr={exit4_err:?}"
    );
    assert_eq!(line_count(counter), 10);

    assert_verbose_diagnostics(repo);

    // 6. Filter that excludes the entire tree fails closed (runs uncached).
    fs::write(repo.join(".dejatest.toml"), "ignore = [\"**\"]\n").unwrap();
    let empty_tree = run_dejatest(repo, &["--", "sh", "-c", "echo empty-ok"]);
    assert_eq!(empty_tree.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&empty_tree.stderr).contains("filtered tree is empty"));

    // 7. Malformed `.dejatest.toml` falls back to running uncached with a clear warning.
    fs::write(repo.join(".dejatest.toml"), "unknown_key = true\n").unwrap();
    let bad_cfg = run_dejatest(repo, &["--", "sh", "-c", "echo still-runs"]);
    assert_eq!(bad_cfg.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&bad_cfg.stdout), "still-runs\n");
    assert!(String::from_utf8_lossy(&bad_cfg.stderr).contains("invalid .dejatest.toml"));

    assert_local_config_env_globs_and_max_age(root, repo);
}

fn assert_local_config_env_globs_and_max_age(root: &Path, repo: &Path) {
    // 8. Personal `<git-common-dir>/dejatest/config.toml` works with zero repo files,
    //    supports env globs + `max_age`, and is shared across linked worktrees.
    fs::remove_file(repo.join(".dejatest.toml")).unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-q", "-m", "snapshot for worktree"]);
    let local_cfg = repo.join(".git/dejatest/config.toml");
    fs::create_dir_all(local_cfg.parent().unwrap()).unwrap();
    fs::write(
        &local_cfg,
        "env = [\"LOCAL_ONLY_VAR\", \"DATASETS_*\"]\nignore = [\"docs/\"]\nmax_age = \"60s\"\n",
    )
    .unwrap();

    let wt = root.join("local-cfg-wt");
    run_git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "local-cfg",
            wt.to_str().unwrap(),
        ],
    );
    let local_cmd = [
        "sh",
        "-c",
        "printf 'v=%s ds=%s\\n' \"$LOCAL_ONLY_VAR\" \"$DATASETS_A\"",
    ];
    let l1 = run_dejatest_with_env(
        repo,
        &["--", local_cmd[0], local_cmd[1], local_cmd[2]],
        &[("LOCAL_ONLY_VAR", "a"), ("DATASETS_A", "one")],
    );
    assert_eq!(String::from_utf8_lossy(&l1.stdout), "v=a ds=one\n");
    let l2 = run_dejatest_with_env(
        &wt,
        &["--", local_cmd[0], local_cmd[1], local_cmd[2]],
        &[("LOCAL_ONLY_VAR", "a"), ("DATASETS_A", "one")],
    );
    assert!(
        String::from_utf8_lossy(&l2.stderr).contains("dejatest: cached"),
        "stderr={}",
        String::from_utf8_lossy(&l2.stderr)
    );
    let l3 = run_dejatest_with_env(
        &wt,
        &["--", local_cmd[0], local_cmd[1], local_cmd[2]],
        &[("LOCAL_ONLY_VAR", "a"), ("DATASETS_A", "two")],
    );
    assert_eq!(String::from_utf8_lossy(&l3.stdout), "v=a ds=two\n");
    assert!(!String::from_utf8_lossy(&l3.stderr).contains("dejatest: cached"));

    // After `max_age = "1s"` elapses, the cached entry expires and re-executes; if
    // the rerun fails, raising `max_age` must not resurrect the expired pass.
    let exp_flag = root.join("exp_fail");
    let exp_cmd = format!(
        "if [ -f '{}' ]; then echo expired-fail >&2; exit 4; else echo expired-ok; fi",
        exp_flag.display()
    );
    assert_eq!(
        run_dejatest(&wt, &["--", "sh", "-c", &exp_cmd])
            .status
            .code(),
        Some(0)
    );
    fs::write(
        &local_cfg,
        "env = [\"LOCAL_ONLY_VAR\", \"DATASETS_*\"]\nignore = [\"docs/\"]\nmax_age = \"1s\"\n",
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(1_050));
    fs::write(&exp_flag, "1").unwrap();
    let expired = run_dejatest(&wt, &["--", "sh", "-c", &exp_cmd]);
    assert_eq!(expired.status.code(), Some(4));
    assert!(!String::from_utf8_lossy(&expired.stderr).contains("dejatest: cached"));

    fs::write(
        &local_cfg,
        "env = [\"LOCAL_ONLY_VAR\", \"DATASETS_*\"]\nignore = [\"docs/\"]\nmax_age = \"60s\"\n",
    )
    .unwrap();
    let after_relax = run_dejatest(&wt, &["--", "sh", "-c", &exp_cmd]);
    assert_eq!(
        after_relax.status.code(),
        Some(4),
        "expired entry disproved by rerun must not resurrect when max_age grows"
    );

    // Modifying personal local config mid-run prevents caching and reports it in verbose mode.
    assert_local_config_dirty_and_verbose_context(&wt, &local_cfg);
    assert_negated_ignore_missing_files_and_external_binary(root, &wt, &local_cfg);
}

fn assert_negated_ignore_missing_files_and_external_binary(
    root: &Path,
    wt: &Path,
    local_cfg: &Path,
) {
    // `!pattern` re-includes a file under an ignored directory (including wildcard
    // exceptions under a single-prefix positive), and missing `files` appear in `--verbose`.
    fs::create_dir_all(wt.join("docs/fixtures")).unwrap();
    fs::write(wt.join("docs/ignore.md"), "ig1\n").unwrap();
    fs::write(wt.join("docs/fixtures/keep.md"), "keep1\n").unwrap();
    fs::write(
        local_cfg,
        "files = [\".env.typo\"]\nignore = [\"docs/\", \"!**/keep.md\"]\n",
    )
    .unwrap();
    let keep_cmd = ["sh", "-c", "cat docs/fixtures/keep.md"];
    let k1 = run_dejatest(
        wt,
        &["--verbose", "--", keep_cmd[0], keep_cmd[1], keep_cmd[2]],
    );
    assert_eq!(String::from_utf8_lossy(&k1.stdout), "keep1\n");
    assert!(
        String::from_utf8_lossy(&k1.stderr).contains("missing files: .env.typo"),
        "stderr={}",
        String::from_utf8_lossy(&k1.stderr)
    );
    fs::write(wt.join("docs/ignore.md"), "ig2\n").unwrap();
    let k2 = run_dejatest(wt, &["--", keep_cmd[0], keep_cmd[1], keep_cmd[2]]);
    assert!(
        String::from_utf8_lossy(&k2.stderr).contains("dejatest: cached"),
        "ignored sibling edit must still hit"
    );
    fs::write(wt.join("docs/fixtures/keep.md"), "keep2\n").unwrap();
    let k3 = run_dejatest(wt, &["--", keep_cmd[0], keep_cmd[1], keep_cmd[2]]);
    assert_eq!(String::from_utf8_lossy(&k3.stdout), "keep2\n");
    assert!(!String::from_utf8_lossy(&k3.stderr).contains("dejatest: cached"));

    // Replacing an external executable in place at the same path (including a same-size
    // edit with a different mtime) invalidates the cache.
    let ext_bin = root.join("ext-tool");
    fs::write(&ext_bin, "#!/bin/sh\necho ext-v1\n").unwrap();
    fs::set_permissions(&ext_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let ext_str = ext_bin.to_str().unwrap();
    let e1 = run_dejatest(wt, &["--", ext_str]);
    assert_eq!(String::from_utf8_lossy(&e1.stdout), "ext-v1\n");
    let e2 = run_dejatest(wt, &["--", ext_str]);
    assert!(String::from_utf8_lossy(&e2.stderr).contains("dejatest: cached"));
    let orig_mtime = fs::metadata(&ext_bin).unwrap().modified().unwrap();
    fs::write(&ext_bin, "#!/bin/sh\necho ext-v2\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&ext_bin)
        .unwrap()
        .set_modified(orig_mtime + Duration::from_secs(2))
        .unwrap();
    let e3 = run_dejatest(wt, &["--", ext_str]);
    assert_eq!(String::from_utf8_lossy(&e3.stdout), "ext-v2\n");
    assert!(!String::from_utf8_lossy(&e3.stderr).contains("dejatest: cached"));

    assert_miss_explanations_and_cwd_stats(wt, local_cfg);
}

fn assert_miss_explanations_and_cwd_stats(wt: &Path, local_cfg: &Path) {
    fs::write(local_cfg, "env = [\"DATASETS_*\"]\n").unwrap();

    // First run explains `no recorded pass for this command` and shows pattern count when no env vars match.
    let cmd = ["sh", "-c", "cat app.txt"];
    let r1 = run_dejatest(wt, &["--verbose", "--", cmd[0], cmd[1], cmd[2]]);
    let err1 = String::from_utf8_lossy(&r1.stderr);
    assert!(
        err1.contains("dejatest: miss (no recorded pass for this command)")
            && err1.contains("env none (1 pattern, 0 matches)"),
        "stderr={err1:?}"
    );

    // Tree change names the modified file in `--verbose`.
    fs::write(wt.join("app.txt"), "miss-v2\n").unwrap();
    let r2 = run_dejatest(wt, &["--verbose", "--", cmd[0], cmd[1], cmd[2]]);
    let err2 = String::from_utf8_lossy(&r2.stderr);
    assert!(
        err2.contains("dejatest: miss (tree changed: app.txt)"),
        "stderr={err2:?}"
    );

    // Env change names the variable without leaking its value.
    let r3 = run_dejatest_with_env(
        wt,
        &["--verbose", "--", cmd[0], cmd[1], cmd[2]],
        &[("DATASETS_SECRET", "top-secret-val")],
    );
    let err3 = String::from_utf8_lossy(&r3.stderr);
    assert!(
        err3.contains("dejatest: miss (env changed: DATASETS_SECRET)")
            && !err3.contains("top-secret-val"),
        "stderr={err3:?}"
    );

    // `--fresh` reports forced rerun.
    let r4 = run_dejatest(wt, &["--fresh", "--verbose", "--", cmd[0], cmd[1], cmd[2]]);
    assert!(
        String::from_utf8_lossy(&r4.stderr).contains("dejatest: miss (forced fresh run)"),
        "stderr={}",
        String::from_utf8_lossy(&r4.stderr)
    );

    // Toggling `--scope` on an in-repo script reports `scope changed` without false `executable changed`.
    let scope_miss = run_dejatest(wt, &["--verbose", "--", "./run.sh"]);
    assert_eq!(scope_miss.status.code(), Some(0));
    let scope_on = run_dejatest(wt, &["--verbose", "--scope", "backend", "--", "./run.sh"]);
    let scope_on_err = String::from_utf8_lossy(&scope_on.stderr);
    assert!(
        scope_on_err.contains("dejatest: miss (scope changed)")
            && !scope_on_err.contains("executable changed"),
        "stderr={scope_on_err:?}"
    );

    // Changing ignore rules and gitignored configured extra files report their respective reasons.
    fs::write(local_cfg, "ignore = [\"docs/\"]\nfiles = [\".env\"]\n").unwrap();
    fs::write(wt.join(".env"), "A=1\n").unwrap();
    let ig_miss = run_dejatest(wt, &["--verbose", "--", cmd[0], cmd[1], cmd[2]]);
    let ig_err = String::from_utf8_lossy(&ig_miss.stderr);
    assert!(
        ig_err.contains("ignore rules changed") && ig_err.contains("configured files changed"),
        "stderr={ig_err:?}"
    );
    fs::write(wt.join(".env"), "A=2\n").unwrap();
    let file_miss = run_dejatest(wt, &["--verbose", "--", cmd[0], cmd[1], cmd[2]]);
    assert!(
        String::from_utf8_lossy(&file_miss.stderr)
            .contains("dejatest: miss (configured files changed)"),
        "stderr={}",
        String::from_utf8_lossy(&file_miss.stderr)
    );

    // Expired entry reports expiry duration vs limit.
    fs::write(local_cfg, "max_age = \"1s\"\n").unwrap();
    let exp_cmd = ["sh", "-c", "echo exp-miss"];
    assert_eq!(
        run_dejatest(wt, &["--", exp_cmd[0], exp_cmd[1], exp_cmd[2]])
            .status
            .code(),
        Some(0)
    );
    std::thread::sleep(Duration::from_millis(1_050));
    let r5 = run_dejatest(wt, &["--verbose", "--", exp_cmd[0], exp_cmd[1], exp_cmd[2]]);
    let err5 = String::from_utf8_lossy(&r5.stderr);
    assert!(
        err5.contains("dejatest: miss (expired:") && err5.contains(">= 1.0s)"),
        "stderr={err5:?}"
    );

    // Running the same command in a subdirectory records a separate `[dir]` row in `stats`.
    let sub = wt.join("subpkg");
    fs::create_dir_all(&sub).unwrap();
    let sub_cmd = ["sh", "-c", "echo same-cmd"];
    for _ in 0..3 {
        assert_eq!(
            run_dejatest(wt, &["--", sub_cmd[0], sub_cmd[1], sub_cmd[2]])
                .status
                .code(),
            Some(0)
        );
        assert_eq!(
            run_dejatest(&sub, &["--", sub_cmd[0], sub_cmd[1], sub_cmd[2]])
                .status
                .code(),
            Some(0)
        );
    }
    let stats_out = String::from_utf8_lossy(&run_dejatest(wt, &["stats"]).stdout).into_owned();
    assert!(
        stats_out.contains("[subpkg] sh -c 'echo same-cmd'")
            && stats_out.contains("\nsh -c 'echo same-cmd' "),
        "stats must separate root and subdir runs: {stats_out}"
    );

    assert_config_rules(wt, local_cfg);
}

fn assert_config_rules(wt: &Path, local_cfg: &Path) {
    fs::write(wt.join("outside.txt"), "o1\n").unwrap();
    fs::write(
        local_cfg,
        r#"
[[rules]]
command = ["sh", "-c", "cat backend/*"]
scope = ["backend/", "app.txt"]

[[rules]]
cwd = "subpkg"
ignore = ["outside.txt"]
env = ["SUBPKG_MODE"]

[[rules]]
command = ["./run.sh", "e2e*"]
cache = false
"#,
    )
    .unwrap();
    let cmd = ["sh", "-c", "cat backend/app.py"];

    // Rule-matched scope caches and shares key with equivalent literal CLI `--scope` args.
    let s1 = run_dejatest(wt, &["--verbose", "--", cmd[0], cmd[1], cmd[2]]);
    assert_eq!(s1.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&s1.stderr).contains("rule command=sh -c 'cat backend/*'"),
        "stderr={}",
        String::from_utf8_lossy(&s1.stderr)
    );
    let s2 = run_dejatest(
        wt,
        &[
            "--scope", "backend", "--scope", "app.txt", "--", cmd[0], cmd[1], cmd[2],
        ],
    );
    assert!(
        String::from_utf8_lossy(&s2.stderr).contains("dejatest: cached"),
        "rule scope and equivalent literal CLI scopes must share cache entry"
    );

    // Editing a file outside the rule scope still hits; editing an included path misses.
    fs::write(wt.join("outside.txt"), "o2\n").unwrap();
    let s3 = run_dejatest(wt, &["--", cmd[0], cmd[1], cmd[2]]);
    assert!(String::from_utf8_lossy(&s3.stderr).contains("dejatest: cached"));

    fs::write(wt.join("app.txt"), "in-rule-scope\n").unwrap();
    let s4 = run_dejatest(wt, &["--verbose", "--", cmd[0], cmd[1], cmd[2]]);
    assert!(
        String::from_utf8_lossy(&s4.stderr).contains("dejatest: miss (tree changed: app.txt)"),
        "stderr={}",
        String::from_utf8_lossy(&s4.stderr)
    );

    // Explicit CLI `--scope` overrides rule `scope`.
    let cli_ov = run_dejatest(
        wt,
        &[
            "explain",
            "--scope",
            "outside.txt",
            "--",
            cmd[0],
            cmd[1],
            cmd[2],
        ],
    );
    let cli_ov_out = String::from_utf8_lossy(&cli_ov.stdout);
    assert!(
        cli_ov_out.contains("Scope:      outside.txt\n")
            && cli_ov_out.contains("Rules:      command=sh -c 'cat backend/*'"),
        "explain={cli_ov_out}"
    );

    assert_cwd_ignore_cache_false_and_rule_symlinks(wt, local_cfg);
    assert_env_exclusions_explain_and_nearest_pass(wt, local_cfg);
}

fn assert_cwd_ignore_cache_false_and_rule_symlinks(wt: &Path, local_cfg: &Path) {
    // `cwd` rule applies per-directory `ignore` + `env` automatically without `--scope`.
    let sub = wt.join("subpkg");
    let sub1 = run_dejatest_with_env(
        &sub,
        &["--", "sh", "-c", "printf '%s' \"$SUBPKG_MODE\""],
        &[("SUBPKG_MODE", "v1")],
    );
    assert_eq!(String::from_utf8_lossy(&sub1.stdout), "v1");
    fs::write(wt.join("outside.txt"), "o3-ignored-for-subpkg\n").unwrap();
    let sub2 = run_dejatest_with_env(
        &sub,
        &["--", "sh", "-c", "printf '%s' \"$SUBPKG_MODE\""],
        &[("SUBPKG_MODE", "v1")],
    );
    assert!(
        String::from_utf8_lossy(&sub2.stderr).contains("dejatest: cached"),
        "cwd rule ignore must keep outside.txt edits from busting subpkg"
    );
    let sub3 = run_dejatest_with_env(
        &sub,
        &[
            "--verbose",
            "--",
            "sh",
            "-c",
            "printf '%s' \"$SUBPKG_MODE\"",
        ],
        &[("SUBPKG_MODE", "v2")],
    );
    assert_eq!(String::from_utf8_lossy(&sub3.stdout), "v2");
    assert!(
        String::from_utf8_lossy(&sub3.stderr).contains("env changed: SUBPKG_MODE"),
        "stderr={}",
        String::from_utf8_lossy(&sub3.stderr)
    );

    // `cache = false` rule runs uncached (even with `--fresh`), works with `.//run.sh`,
    // preserves all matched rules in `--verbose`, and is reported by `explain`.
    fs::write(
        local_cfg,
        r#"
env = ["APP_*", "!APP_LOCK"]

[[rules]]
command = ["./run.sh"]
env = ["APP_LOCK"]

[[rules]]
command = ["./run.sh", "e2e*"]
cache = false
"#,
    )
    .unwrap();
    let e2e_explain = run_dejatest_with_env(
        wt,
        &["explain", "--", ".//run.sh", "e2e-suite"],
        &[("DEJATEST_FRESH", "1")],
    );
    assert_eq!(e2e_explain.status.code(), Some(0));
    let e2e_ex_out = String::from_utf8_lossy(&e2e_explain.stdout);
    assert!(
        e2e_ex_out.contains("Status:     uncached (disabled by rule: command=./run.sh e2e*)")
            && e2e_ex_out.contains("Rules:      command=./run.sh; command=./run.sh e2e*"),
        "explain={e2e_ex_out}"
    );
    for _ in 0..2 {
        let e2e = run_dejatest(
            wt,
            &["--verbose", "--fresh", "--", ".//run.sh", "e2e-suite"],
        );
        assert_eq!(e2e.status.code(), Some(0));
        let e2e_err = String::from_utf8_lossy(&e2e.stderr);
        assert!(
            e2e_err.contains("dejatest: not cached (disabled by rule: command=./run.sh e2e*; rules: command=./run.sh; command=./run.sh e2e*)")
                && !e2e_err.contains("dejatest: cached"),
            "stderr={e2e_err:?}"
        );
    }

    assert_rule_env_override_and_error_sanitization(wt, local_cfg);
    assert_rule_symlinks_and_mid_run_disable(wt, local_cfg);
}

fn assert_rule_env_override_and_error_sanitization(wt: &Path, local_cfg: &Path) {
    // Rule exact positive `APP_LOCK` overrides top-level `!APP_LOCK`.
    let lock_script = wt.join("lock_check.sh");
    fs::write(
        &lock_script,
        "#!/bin/sh\nprintf 'lock=%s\\n' \"$APP_LOCK\"\n",
    )
    .unwrap();
    fs::set_permissions(&lock_script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        local_cfg,
        "env = [\"APP_*\", \"!APP_LOCK\"]\n[[rules]]\ncommand = [\"./lock_check.sh\"]\nenv = [\"APP_LOCK\"]\n",
    )
    .unwrap();
    let l1 = run_dejatest_with_env(wt, &["--", "./lock_check.sh"], &[("APP_LOCK", "1")]);
    assert_eq!(String::from_utf8_lossy(&l1.stdout), "lock=1\n");
    let l2 = run_dejatest_with_env(wt, &["--", "./lock_check.sh"], &[("APP_LOCK", "2")]);
    assert_eq!(String::from_utf8_lossy(&l2.stdout), "lock=2\n");
    assert!(!String::from_utf8_lossy(&l2.stderr).contains("dejatest: cached"));

    // Control characters in missing rule scope errors are sanitized on one stderr line
    // and report `rule `scope`` rather than `--scope`.
    fs::write(
        local_cfg,
        "[[rules]]\ncommand = [\"sh\"]\nscope = [\"nope\\n\\u001b[31m\"]\n",
    )
    .unwrap();
    let bad_rule = run_dejatest(wt, &["--", "sh", "-c", "echo fallback-ok"]);
    assert_eq!(bad_rule.status.code(), Some(0));
    let bad_rule_err = String::from_utf8_lossy(&bad_rule.stderr);
    assert!(
        bad_rule_err.contains("invalid rule `scope`")
            && !bad_rule_err.contains("--scope")
            && !bad_rule_err.contains('\x1b')
            && bad_rule_err.lines().count() == 1,
        "stderr={bad_rule_err:?}"
    );
}

fn assert_rule_symlinks_and_mid_run_disable(wt: &Path, local_cfg: &Path) {
    // Retargeting a nested symlink inside a symlink target (`selected -> active/file`,
    // `active -> good` -> `bad`) invalidates even when both target files are in rule `scope`.
    fs::create_dir_all(wt.join("good")).unwrap();
    fs::create_dir_all(wt.join("bad")).unwrap();
    fs::write(wt.join("good/file"), "GOOD\n").unwrap();
    fs::write(wt.join("bad/file"), "BAD\n").unwrap();
    symlink("good", wt.join("active")).unwrap();
    symlink("active/file", wt.join("selected")).unwrap();
    fs::write(
        local_cfg,
        "[[rules]]\ncommand = [\"cat\", \"selected\"]\nscope = [\"good/file\", \"bad/file\", \"selected\"]\n",
    )
    .unwrap();
    let sym1 = run_dejatest(wt, &["--", "cat", "selected"]);
    assert_eq!(String::from_utf8_lossy(&sym1.stdout), "GOOD\n");
    let sym1_hit = run_dejatest(wt, &["--", "cat", "selected"]);
    assert_eq!(String::from_utf8_lossy(&sym1_hit.stdout), "GOOD\n");
    assert!(String::from_utf8_lossy(&sym1_hit.stderr).contains("dejatest: cached"));
    let _ = fs::remove_file(wt.join("active"));
    symlink("bad", wt.join("active")).unwrap();
    let sym2 = run_dejatest(wt, &["--", "cat", "selected"]);
    assert_eq!(String::from_utf8_lossy(&sym2.stdout), "BAD\n");
    assert!(!String::from_utf8_lossy(&sym2.stderr).contains("dejatest: cached"));

    // Mid-run transition to `cache = false`: synchronize deterministically on the
    // waiter's lock-wait notice before releasing the leader to write `cache = false`.
    fs::write(local_cfg, "").unwrap();
    let gate_dir = local_cfg.parent().unwrap();
    let started = gate_dir.join("dejatest-mid-disable-started");
    let release = gate_dir.join("dejatest-mid-disable-release");
    let _ = fs::remove_file(&started);
    let _ = fs::remove_file(&release);
    let script = format!(
        "touch '{}'; n=0; while [ ! -f '{}' ] && [ \"$n\" -lt 250 ]; do sleep 0.02; n=$((n+1)); done; printf '[[rules]]\\ncommand = [\"sh\"]\\ncache = false\\n' > '{}'; echo mid-dis",
        started.display(),
        release.display(),
        local_cfg.display()
    );
    let wt_buf = wt.to_path_buf();
    let script_leader = script.clone();
    let leader = std::thread::spawn(move || {
        run_dejatest(&wt_buf, &["--verbose", "--", "sh", "-c", &script_leader])
    });
    for _ in 0..200 {
        if started.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(started.exists(), "leader did not start in time");

    let mut waiter_child = spawn_dejatest(wt, &["--verbose", "--", "sh", "-c", &script]);
    let mut reader = std::io::BufReader::new(waiter_child.take_stderr());
    let mut waiter_err = String::new();
    let mut saw_wait = false;
    loop {
        let mut line = String::new();
        let n = std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        if n == 0 {
            break;
        }
        waiter_err.push_str(&line);
        if !saw_wait && line.contains("dejatest: waiting for in-progress run") {
            saw_wait = true;
            fs::write(&release, "go\n").unwrap();
        }
    }
    let waiter_out = waiter_child.wait_with_output();
    let leader_out = leader.join().unwrap();
    let _ = fs::remove_file(&started);
    let _ = fs::remove_file(&release);
    assert_eq!(leader_out.status.code(), Some(0));
    assert_eq!(waiter_out.status.code(), Some(0));
    assert!(
        saw_wait,
        "waiter must enter lock wait before release: {waiter_err:?}"
    );
    assert!(
        String::from_utf8_lossy(&leader_out.stderr)
            .contains("dejatest: not cached (dirty tree: <git-common-dir>/dejatest/config.toml;"),
        "leader stderr={}",
        String::from_utf8_lossy(&leader_out.stderr)
    );
    assert!(
        waiter_err.contains("dejatest: not cached (disabled by rule: command=sh)"),
        "waiter stderr={waiter_err:?}"
    );

    assert_external_ancestor_symlink_invalidation();
}

fn assert_external_ancestor_symlink_invalidation() {
    // End-to-end check: retargeting an external ancestor symlink (`alias -> base`
    // -> `alias -> base/r`) invalidates the cache key and reports `scope changed`
    // even when both target files (`f` and `r/f`) are already in the rule scope.
    let tmp = TempDir::new("ext-ancestor");
    let repo = tmp.0.join("base/r/r");
    fs::create_dir_all(repo.join("r")).unwrap();
    run_git(&repo, &["init", "-q"]);
    fs::write(repo.join("f"), "ROOT_F\n").unwrap();
    fs::write(repo.join("r/f"), "NESTED_F\n").unwrap();
    let alias = tmp.0.join("alias");
    symlink(tmp.0.join("base"), &alias).unwrap();
    symlink(alias.join("r/r/f"), repo.join("via")).unwrap();
    fs::write(
        repo.join(".dejatest.toml"),
        "[[rules]]\ncommand = [\"cat\", \"via\"]\nscope = [\"f\", \"r/f\", \"via\"]\n",
    )
    .unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);

    let r1 = run_dejatest(&repo, &["--", "cat", "via"]);
    assert_eq!(r1.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&r1.stdout), "ROOT_F\n");
    let r1_hit = run_dejatest(&repo, &["--", "cat", "via"]);
    assert!(String::from_utf8_lossy(&r1_hit.stderr).contains("dejatest: cached"));

    fs::remove_file(&alias).unwrap();
    symlink(tmp.0.join("base/r"), &alias).unwrap();
    let r2 = run_dejatest(&repo, &["--verbose", "--", "cat", "via"]);
    assert_eq!(r2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&r2.stdout), "NESTED_F\n");
    let r2_err = String::from_utf8_lossy(&r2.stderr);
    assert!(
        r2_err.contains("dejatest: miss (scope changed)") && !r2_err.contains("dejatest: cached"),
        "stderr={r2_err:?}"
    );
}

fn assert_env_exclusions_explain_and_nearest_pass(wt: &Path, local_cfg: &Path) {
    // `!` exclusions in `env` and `dejatest explain` dry-run.
    fs::write(
        local_cfg,
        "env = [\"DATASETS_*\", \"!DATASETS_LOCK\"]\nignore = [\"docs/\"]\n",
    )
    .unwrap();
    let probe_cmd = ["sh", "-c", "cat app.txt"];
    let ex_miss = run_dejatest_with_env(
        wt,
        &["explain", "--", probe_cmd[0], probe_cmd[1], probe_cmd[2]],
        &[("DATASETS_A", "one"), ("DATASETS_LOCK", "v1")],
    );
    assert_eq!(ex_miss.status.code(), Some(0));
    let ex_miss_out = String::from_utf8_lossy(&ex_miss.stdout);
    assert!(
        ex_miss_out.contains("Status:     MISS")
            && ex_miss_out.contains("DATASETS_A=<")
            && !ex_miss_out.contains("DATASETS_LOCK"),
        "explain={ex_miss_out}"
    );

    // Store with DATASETS_LOCK=v1, then verify DATASETS_LOCK=v2 still hits (excluded!).
    let p1 = run_dejatest_with_env(
        wt,
        &["--verbose", "--", probe_cmd[0], probe_cmd[1], probe_cmd[2]],
        &[("DATASETS_A", "one"), ("DATASETS_LOCK", "v1")],
    );
    assert_eq!(p1.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&p1.stderr).contains("dejatest: stored"),
        "stderr={}",
        String::from_utf8_lossy(&p1.stderr)
    );
    let p2 = run_dejatest_with_env(
        wt,
        &["--", probe_cmd[0], probe_cmd[1], probe_cmd[2]],
        &[("DATASETS_A", "one"), ("DATASETS_LOCK", "v2")],
    );
    assert!(
        String::from_utf8_lossy(&p2.stderr).contains("dejatest: cached"),
        "!DATASETS_LOCK must exclude variable from cache key"
    );

    // `dejatest explain` now reports HIT without running the command, never echoes raw args,
    // and respects `DEJATEST_ACTIVE=1` for nested runs.
    let ex_hit = run_dejatest_with_env(
        wt,
        &["explain", "--", probe_cmd[0], probe_cmd[1], probe_cmd[2]],
        &[("DATASETS_A", "one"), ("DATASETS_LOCK", "v3")],
    );
    assert_eq!(ex_hit.status.code(), Some(0));
    let ex_hit_out = String::from_utf8_lossy(&ex_hit.stdout);
    assert!(
        ex_hit_out.contains("Status:     HIT")
            && ex_hit_out.contains("Command:    sh (+2 args)")
            && !ex_hit_out.contains("cat app.txt"),
        "explain={ex_hit_out}"
    );
    let ex_nested = run_dejatest_with_env(
        wt,
        &["explain", "--", probe_cmd[0], probe_cmd[1], probe_cmd[2]],
        &[("DEJATEST_ACTIVE", "1")],
    );
    assert_eq!(ex_nested.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&ex_nested.stdout)
            .contains("Status:     uncached (nested dejatest run)"),
        "explain={}",
        String::from_utf8_lossy(&ex_nested.stdout)
    );

    assert_nearest_pass_history(wt, local_cfg);
}

fn assert_nearest_pass_history(wt: &Path, local_cfg: &Path) {
    // Nearest-pass comparison: store plain run, then CI=1 run, edit app.txt, then run BOTH
    // plain AND CI=1 -> each mode blames only `app.txt`, NOT `CI`.
    fs::write(local_cfg, "env = [\"DATASETS_*\"]\n").unwrap();
    let near_cmd = ["sh", "-c", "printf '%s:%s\\n' \"$(cat app.txt)\" \"$CI\""];
    assert_eq!(
        run_dejatest(wt, &["--", near_cmd[0], near_cmd[1], near_cmd[2]])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run_dejatest_with_env(
            wt,
            &["--", near_cmd[0], near_cmd[1], near_cmd[2]],
            &[("CI", "1")],
        )
        .status
        .code(),
        Some(0)
    );
    fs::write(wt.join("app.txt"), "nearest-v2\n").unwrap();
    let near_plain = run_dejatest(
        wt,
        &["--verbose", "--", near_cmd[0], near_cmd[1], near_cmd[2]],
    );
    let near_plain_err = String::from_utf8_lossy(&near_plain.stderr);
    assert!(
        near_plain_err.contains("dejatest: miss (tree changed: app.txt)")
            && !near_plain_err.contains("env changed"),
        "first mode should blame only app.txt: stderr={near_plain_err:?}"
    );
    let near_ci = run_dejatest_with_env(
        wt,
        &["--verbose", "--", near_cmd[0], near_cmd[1], near_cmd[2]],
        &[("CI", "1")],
    );
    let near_ci_err = String::from_utf8_lossy(&near_ci.stderr);
    assert!(
        near_ci_err.contains("dejatest: miss (tree changed: app.txt)")
            && !near_ci_err.contains("env changed"),
        "second alternating mode should also blame only app.txt: stderr={near_ci_err:?}"
    );
}

fn assert_local_config_dirty_and_verbose_context(wt: &Path, local_cfg: &Path) {
    let mut_local_cmd = format!(
        "echo '# mid-run' >> '{}'; echo mut-local",
        local_cfg.display()
    );
    let mut_local = run_dejatest(wt, &["--verbose", "--", "sh", "-c", &mut_local_cmd]);
    assert_eq!(mut_local.status.code(), Some(0));
    let mut_local_err = String::from_utf8_lossy(&mut_local.stderr);
    assert!(
        mut_local_err
            .contains("dejatest: not cached (dirty tree: <git-common-dir>/dejatest/config.toml;"),
        "stderr={mut_local_err:?}"
    );

    // Remote secret env vars are stripped from child test processes.
    let strip_out = run_dejatest_with_env(
        wt,
        &[
            "--",
            "sh",
            "-c",
            "printf '%s|%s|%s|%s' \"$DEJATEST_S3_ACCESS_KEY_ID\" \"$DEJATEST_S3_SECRET_ACCESS_KEY\" \"$DEJATEST_S3_SESSION_TOKEN\" \"$DEJATEST_REMOTE_SIGNING_KEY\"",
        ],
        &[
            ("DEJATEST_S3_ACCESS_KEY_ID", "ak-secret"),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", "sk-secret"),
            ("DEJATEST_S3_SESSION_TOKEN", "st-secret"),
            ("DEJATEST_REMOTE_SIGNING_KEY", "sig-secret"),
        ],
    );
    assert_eq!(strip_out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&strip_out.stdout),
        "|||",
        "remote secret env vars must be stripped from child processes"
    );

    // Verbose mode prints safe env context (plain MIX_ENV, hashed custom var).
    let ctx_v = run_dejatest_with_env(
        wt,
        &["--verbose", "--", "sh", "-c", "echo ctx-check"],
        &[("MIX_ENV", "test"), ("LOCAL_ONLY_VAR", "super-secret")],
    );
    let ctx_err = String::from_utf8_lossy(&ctx_v.stderr);
    assert!(
        ctx_err.contains("MIX_ENV=test")
            && ctx_err.contains("LOCAL_ONLY_VAR=<")
            && !ctx_err.contains("super-secret"),
        "stderr={ctx_err:?}"
    );
}

fn assert_verbose_diagnostics(repo: &Path) {
    // Verbose mode reports stored runs and exact dirty paths (without duplicating `.dejatest.toml`).
    let stored_v = run_dejatest(repo, &["--verbose", "--", "sh", "-c", "echo clean-v"]);
    assert_eq!(stored_v.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&stored_v.stderr).contains("dejatest: stored (tree "),
        "stderr={}",
        String::from_utf8_lossy(&stored_v.stderr)
    );

    let orig_toml = fs::read_to_string(repo.join(".dejatest.toml")).unwrap();
    let dirty_v = run_dejatest_with_env(
        repo,
        &[
            "--",
            "sh",
            "-c",
            "echo '# d' >> .dejatest.toml; for i in 1 2 3 4 5; do echo x > \"dirty_$i.txt\"; done; echo done",
        ],
        &[("DEJATEST_VERBOSE", "1")],
    );
    assert_eq!(dirty_v.status.code(), Some(0));
    let dirty_err = String::from_utf8_lossy(&dirty_v.stderr);
    assert!(
        dirty_err.contains("dejatest: not cached (dirty tree: ")
            && dirty_err.matches(".dejatest.toml").count() == 1
            && dirty_err.contains("(+1 more)"),
        "stderr={dirty_err:?}"
    );
    fs::write(repo.join(".dejatest.toml"), &orig_toml).unwrap();
    for i in 1..=5 {
        let _ = fs::remove_file(repo.join(format!("dirty_{i}.txt")));
    }

    // Inherited `DEJATEST_VERBOSE=1` must NOT leak nested diagnostic lines into cached output.
    let nested_v = run_dejatest_with_env(
        repo,
        &["--", dejatest_bin(), "--", "sh", "-c", "echo inner-v"],
        &[("DEJATEST_VERBOSE", "1")],
    );
    assert_eq!(nested_v.status.code(), Some(0));
    let nested_hit = run_dejatest(
        repo,
        &["--", dejatest_bin(), "--", "sh", "-c", "echo inner-v"],
    );
    let nested_hit_err = String::from_utf8_lossy(&nested_hit.stderr);
    assert!(nested_hit_err.contains("dejatest: cached"));
    assert!(
        !nested_hit_err.contains("nested dejatest run"),
        "nested verbose notice must not be cached: {nested_hit_err:?}"
    );

    // Control characters in mid-run config errors are sanitized on a single stderr line.
    let bad_err_v = run_dejatest(
        repo,
        &[
            "--verbose",
            "--",
            "sh",
            "-c",
            "printf 'env = [\"bad\\033[31m\\n\"]\\n' > .dejatest.toml; echo ok",
        ],
    );
    let bad_err_stderr = String::from_utf8_lossy(&bad_err_v.stderr);
    assert!(bad_err_stderr.contains("dejatest: not cached (dirty inputs: "));
    assert!(
        !bad_err_stderr.contains('\x1b'),
        "stderr={bad_err_stderr:?}"
    );
    fs::write(repo.join(".dejatest.toml"), &orig_toml).unwrap();

    // Verbose mode explains DEJATEST_DISABLE bypass too.
    let dis_v = run_dejatest_with_env(
        repo,
        &["--verbose", "--", "sh", "-c", "echo off"],
        &[("DEJATEST_DISABLE", "1")],
    );
    assert!(
        String::from_utf8_lossy(&dis_v.stderr)
            .contains("dejatest: not cached (disabled via DEJATEST_DISABLE)")
    );
}
