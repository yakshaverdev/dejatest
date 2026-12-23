#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static SHIM_SEQ: AtomicU64 = AtomicU64::new(0);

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
        let seq = SHIM_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "dejatest-shim-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dejatest_bin() -> &'static str {
    env!("CARGO_BIN_EXE_dejatest")
}

fn run_git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    for var in GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    let out = cmd
        .args(args)
        .current_dir(dir)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
}

fn run_with_path(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    path_env: &OsString,
    extra: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(program);
    for var in GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env_remove("DEJATEST_ACTIVE")
        .env_remove("DEJATEST_FRESH")
        .env_remove("DEJATEST_DISABLE")
        .env_remove("DEJATEST_SHIM_VISITED")
        .env_remove("DEJATEST_SHIM_DEPTH")
        .env_remove("MIX_TEST_PARTITION")
        .env_remove("UPDATE_EXPECT")
        .env_remove("UPDATE_SNAPSHOTS")
        .env_remove("INSTA_UPDATE")
        .env_remove("PYTEST_ADDOPTS")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .env("PATH", path_env)
        .args(args)
        .current_dir(cwd);
    for (k, v) in extra {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn line_count(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

fn setup_fake_mix_env(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, OsString) {
    let repo = root.join("repo");
    let shim_dir = root.join("shims");
    let real_bin_dir = root.join("real-bin");
    let counter = root.join("mix-runs.log");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&real_bin_dir).unwrap();

    run_git(&repo, &["init", "-q"]);
    fs::write(repo.join("lib.ex"), "defmodule M, do: :ok\n").unwrap();
    run_git(&repo, &["add", "lib.ex"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);

    let fake_mix = real_bin_dir.join("mix");
    fs::write(
        &fake_mix,
        format!(
            "#!/bin/sh\necho x >> '{}'\nprintf 'mix:%s:p=%s\\n' \"$*\" \"$MIX_TEST_PARTITION\"\nif [ \"$1\" = \"test\" ] && [ \"$FAIL_MIX\" = \"1\" ]; then exit 3; fi\n",
            counter.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_mix, fs::Permissions::from_mode(0o755)).unwrap();

    // Fake `iex` that resolves `mix` on PATH (just like real Elixir's `iex -S mix`).
    let fake_iex = real_bin_dir.join("iex");
    fs::write(&fake_iex, "#!/bin/sh\ncommand -v mix\n").unwrap();
    fs::set_permissions(&fake_iex, fs::Permissions::from_mode(0o755)).unwrap();

    let mut path_entries = vec![shim_dir.clone(), real_bin_dir.clone()];
    if let Some(sys_path) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&sys_path));
    }
    let test_path = std::env::join_paths(path_entries).unwrap();
    (repo, shim_dir, real_bin_dir, counter, test_path)
}

#[test]
fn shim_install_intercept_passthrough_and_safety() {
    let tmp = TempDir::new("lifecycle");
    let (repo, shim_dir, real_bin_dir, counter, test_path) = setup_fake_mix_env(&tmp.0);
    let shim_env = [("DEJATEST_SHIM_DIR", shim_dir.to_str().unwrap())];

    // 1. Install, path, status, and iex PATH stripping.
    let install = run_with_path(
        Path::new(dejatest_bin()),
        &["shim", "install"],
        &repo,
        &test_path,
        &shim_env,
    );
    assert_eq!(install.status.code(), Some(0));
    let shimmed_mix = shim_dir.join("mix");
    assert!(
        fs::symlink_metadata(&shimmed_mix)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    let iex_out = run_with_path(
        &shim_dir.join("iex"),
        &["-S", "mix"],
        &repo,
        &test_path,
        &shim_env,
    );
    assert_eq!(iex_out.status.code(), Some(0));
    assert_eq!(
        PathBuf::from(String::from_utf8_lossy(&iex_out.stdout).trim()),
        real_bin_dir.join("mix"),
        "iex shim must strip shim dir from PATH so `iex -S mix` finds real mix"
    );

    let status_out = run_with_path(
        Path::new(dejatest_bin()),
        &["shim", "status"],
        &repo,
        &test_path,
        &shim_env,
    );
    let status_str = String::from_utf8_lossy(&status_out.stdout);
    assert!(status_str.contains("On PATH:        yes"), "{status_str}");

    assert_mix_cache_and_passthrough(&shimmed_mix, &repo, &counter, &test_path);
    assert_shim_safety_invariants(
        &tmp.0,
        &repo,
        &real_bin_dir,
        &shim_dir,
        &test_path,
        &shim_env,
    );
}

fn assert_mix_cache_and_passthrough(
    shimmed_mix: &Path,
    repo: &Path,
    counter: &Path,
    test_path: &OsString,
) {
    // Shimmed `mix test` misses, hits, shares key with explicit `dejatest -- mix test`,
    // and isolates `MIX_TEST_PARTITION`.
    let m1 = run_with_path(shimmed_mix, &["test"], repo, test_path, &[]);
    assert_eq!(String::from_utf8_lossy(&m1.stdout), "mix:test:p=\n");
    assert_eq!(line_count(counter), 1);

    let m2 = run_with_path(shimmed_mix, &["test"], repo, test_path, &[]);
    assert!(String::from_utf8_lossy(&m2.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(counter), 1);

    let explicit = run_with_path(
        Path::new(dejatest_bin()),
        &["--", "mix", "test"],
        repo,
        test_path,
        &[],
    );
    assert!(String::from_utf8_lossy(&explicit.stderr).contains("dejatest: cached"));
    assert_eq!(line_count(counter), 1);

    let p1 = run_with_path(
        shimmed_mix,
        &["test", "--partitions", "2"],
        repo,
        test_path,
        &[("MIX_TEST_PARTITION", "1")],
    );
    let p2 = run_with_path(
        shimmed_mix,
        &["test", "--partitions", "2"],
        repo,
        test_path,
        &[("MIX_TEST_PARTITION", "2")],
    );
    assert_eq!(
        String::from_utf8_lossy(&p1.stdout),
        "mix:test --partitions 2:p=1\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&p2.stdout),
        "mix:test --partitions 2:p=2\n"
    );
    assert_eq!(line_count(counter), 3, "partitions must not collide");

    let fresh_fail = run_with_path(
        shimmed_mix,
        &["test"],
        repo,
        test_path,
        &[("DEJATEST_FRESH", "1"), ("FAIL_MIX", "1")],
    );
    assert_eq!(fresh_fail.status.code(), Some(3));
    let cached_fail = run_with_path(shimmed_mix, &["test"], repo, test_path, &[]);
    assert_eq!(cached_fail.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&cached_fail.stderr).contains("rerun with DEJATEST_FRESH=1"));

    let server = run_with_path(shimmed_mix, &["phx.server"], repo, test_path, &[]);
    assert_eq!(
        String::from_utf8_lossy(&server.stdout),
        "mix:phx.server:p=\n"
    );
    let stale = run_with_path(shimmed_mix, &["test", "--stale"], repo, test_path, &[]);
    assert_eq!(
        String::from_utf8_lossy(&stale.stdout),
        "mix:test --stale:p=\n"
    );
    let disabled = run_with_path(
        shimmed_mix,
        &["test"],
        repo,
        test_path,
        &[("DEJATEST_DISABLE", "1")],
    );
    assert_eq!(disabled.status.code(), Some(0));
    assert_eq!(line_count(counter), 7);
}

fn assert_shim_safety_invariants(
    root: &Path,
    repo: &Path,
    real_bin_dir: &Path,
    shim_dir: &Path,
    test_path: &OsString,
    shim_env: &[(&str, &str)],
) {
    // 1. Renamed binary symlink (`dt --version`) runs CLI rather than shim lookup.
    let renamed = root.join("dt");
    symlink(dejatest_bin(), &renamed).unwrap();
    let ver = run_with_path(&renamed, &["--version"], repo, test_path, &[]);
    assert_eq!(ver.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ver.stdout).contains("dejatest"));

    // 2. Two distinct copies of dejatest on PATH never loop infinitely; both
    //    skip themselves and resolve the real binary cleanly.
    let first_copy_dir = root.join("copy-a");
    let second_copy_dir = root.join("copy-b");
    fs::create_dir_all(&first_copy_dir).unwrap();
    fs::create_dir_all(&second_copy_dir).unwrap();
    fs::copy(dejatest_bin(), first_copy_dir.join("mix")).unwrap();
    fs::copy(dejatest_bin(), second_copy_dir.join("mix")).unwrap();
    let mut loop_entries = vec![
        first_copy_dir.clone(),
        second_copy_dir,
        real_bin_dir.to_path_buf(),
    ];
    if let Some(sys_path) = std::env::var_os("PATH") {
        loop_entries.extend(std::env::split_paths(&sys_path));
    }
    let loop_path = std::env::join_paths(loop_entries).unwrap();
    let no_loop = run_with_path(
        &first_copy_dir.join("mix"),
        &["phx.server"],
        repo,
        &loop_path,
        &[],
    );
    assert_eq!(no_loop.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&no_loop.stdout),
        "mix:phx.server:p=\n"
    );

    // 3. Foreign symlinks (including `dejatest-custom-wrapper`) are neither overwritten nor deleted.
    let foreign_dir = root.join("foreign");
    fs::create_dir_all(&foreign_dir).unwrap();
    let foreign_cargo = foreign_dir.join("cargo");
    symlink("/opt/dejatest-custom-wrapper", &foreign_cargo).unwrap();
    let foreign_env = [("DEJATEST_SHIM_DIR", foreign_dir.to_str().unwrap())];
    let bad_install = run_with_path(
        Path::new(dejatest_bin()),
        &["shim", "install"],
        repo,
        test_path,
        &foreign_env,
    );
    assert_ne!(
        bad_install.status.code(),
        Some(0),
        "must refuse foreign symlink"
    );
    assert!(
        !foreign_dir.join("mix").exists(),
        "refusal must not leave partial install"
    );

    let uninst_foreign = run_with_path(
        Path::new(dejatest_bin()),
        &["shim", "uninstall"],
        repo,
        test_path,
        &foreign_env,
    );
    assert_eq!(uninst_foreign.status.code(), Some(0));
    assert_eq!(
        fs::read_link(&foreign_cargo).unwrap(),
        Path::new("/opt/dejatest-custom-wrapper"),
        "uninstall must not remove foreign symlink"
    );

    // 4. Deep legitimate nested passthrough chain (12 hops) succeeds cleanly.
    let fake_npm = real_bin_dir.join("npm");
    fs::write(
        &fake_npm,
        "#!/bin/sh\nn=$2\nif [ \"$n\" -gt 0 ]; then exec npm run $((n-1)); else echo chain-ok; fi\n",
    )
    .unwrap();
    fs::set_permissions(&fake_npm, fs::Permissions::from_mode(0o755)).unwrap();
    let chain = run_with_path(&shim_dir.join("npm"), &["run", "12"], repo, test_path, &[]);
    assert_eq!(chain.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&chain.stdout), "chain-ok\n");

    // 5. Uninstall cleanly removes dejatest-owned shims.
    let uninstall = run_with_path(
        Path::new(dejatest_bin()),
        &["shim", "uninstall"],
        repo,
        test_path,
        shim_env,
    );
    assert_eq!(uninstall.status.code(), Some(0));
    assert!(!shim_dir.join("mix").exists());
}
