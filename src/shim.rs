use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[cfg(not(unix))]
use crate::cache::exit_code_from_i32;
use crate::cache::{RunOptions, env_flag_enabled, execute_cached_to_exit_code};
use crate::cli::ShimAction;
use crate::git::GitRepo;
use crate::key::{resolve_executable_skipping, same_file};
use crate::runner::ACTIVE_ENV_VAR;

/// Environment variable to override the shim installation directory.
pub const SHIM_DIR_ENV_VAR: &str = "DEJATEST_SHIM_DIR";

/// Environment variable that disables shim caching (passes straight through).
pub const DISABLE_ENV_VAR: &str = "DEJATEST_DISABLE";

/// Internal recursion guards across `exec` passthrough hops.
const SHIM_VISITED_ENV_VAR: &str = "DEJATEST_SHIM_VISITED";
const SHIM_DEPTH_ENV_VAR: &str = "DEJATEST_SHIM_DEPTH";
const MAX_SHIM_DEPTH: usize = 100;
const MANIFEST_FILE: &str = ".dejatest-shims";

/// Native test runner commands intercepted by transparent PATH shims.
pub const SUPPORTED_SHIMS: &[&str] = &[
    "bun", "cargo", "jest", "mix", "npm", "pnpm", "pytest", "rspec", "vitest",
];

/// Companion shims that strip the shim directory from `PATH` before execing the
/// real binary. Needed for Elixir's `iex -S mix` and `elixir -S mix`, which
/// search `PATH` for `mix` and load it as Elixir source code.
pub const PASSTHROUGH_PATH_SHIMS: &[&str] = &["elixir", "iex"];

const SNAPSHOT_UPDATE_ENV_VARS: &[&str] = &["INSTA_UPDATE", "UPDATE_EXPECT", "UPDATE_SNAPSHOTS"];

/// Inspect `argv[0]` to see whether `dejatest` was invoked through one of its
/// known shim symlink names. Renamed binaries (e.g. `dejatest-linux-x64` or
/// `dt`) are never misidentified as shims.
#[must_use]
pub fn detect_shimmed_tool(argv0: Option<&OsStr>) -> Option<String> {
    let name = Path::new(argv0?).file_name()?.to_str()?;
    let stripped = name.strip_suffix(".exe").unwrap_or(name);
    if SUPPORTED_SHIMS.contains(&stripped) || PASSTHROUGH_PATH_SHIMS.contains(&stripped) {
        Some(stripped.to_string())
    } else {
        None
    }
}

/// Dispatch an invocation that arrived through a shim symlink (e.g. `mix test`).
#[must_use = "propagate the process exit code"]
pub fn dispatch(tool: &str, argv0: Option<&OsStr>, args: &[OsString]) -> ExitCode {
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            err_line(&format!(
                "dejatest: failed to determine current directory: {err}"
            ));
            return ExitCode::from(1);
        }
    };

    let Ok(self_exe) = env::current_exe() else {
        err_line("dejatest: failed to resolve current executable path");
        return ExitCode::from(1);
    };

    let depth = env::var(SHIM_DEPTH_ENV_VAR)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if depth >= MAX_SHIM_DEPTH {
        err_line(&format!(
            "dejatest: shim recursion limit exceeded for `{tool}`"
        ));
        return ExitCode::from(127);
    }

    // Deduplicate visited binary paths so deep legitimate chains (`npm run` ->
    // `npm run` ...) keep `visited` small while multiple copies/hardlinks on
    // PATH never loop.
    let mut visited = load_visited_paths();
    push_unique_path(&mut visited, self_exe.clone());
    if let Some(arg0) = argv0 {
        let p = Path::new(arg0);
        if p.components().count() > 1 {
            push_unique_path(&mut visited, cwd.join(p));
        }
    }

    let Some(real_bin) = resolve_executable_skipping(
        OsStr::new(tool),
        &cwd,
        env::var_os("PATH").as_deref(),
        &visited,
    ) else {
        err_line(&format!("dejatest: {tool}: command not found"));
        return ExitCode::from(127);
    };

    // Companion shims (`elixir`, `iex`) strip our shim directory from PATH so
    // `iex -S mix` / `elixir -S mix` find the real Elixir `mix` script.
    if PASSTHROUGH_PATH_SHIMS.contains(&tool) {
        let cleaned_path = strip_shim_dirs_from_path(&cwd, &self_exe, argv0);
        return exec_passthrough(
            &real_bin,
            args,
            &visited,
            depth + 1,
            cleaned_path.as_deref(),
        );
    }

    let skip_cache = env::var_os(ACTIVE_ENV_VAR).is_some()
        || env_flag_enabled(DISABLE_ENV_VAR)
        || snapshot_update_env_active()
        || !should_cache_with_context(
            tool,
            args,
            io::stdin().is_terminal(),
            env::var("PYTEST_ADDOPTS").ok().as_deref(),
        );

    if skip_cache {
        return exec_passthrough(&real_bin, args, &visited, depth + 1, None);
    }

    // Discover the repository once; outside a supported git repo, exec directly
    // so the real tool keeps its native TTY instead of running through pipes.
    let Ok(repo) = GitRepo::discover(&cwd) else {
        return exec_passthrough(&real_bin, args, &visited, depth + 1, None);
    };

    let mut command = Vec::with_capacity(args.len() + 1);
    command.push(OsString::from(tool));
    command.extend_from_slice(args);

    let options = RunOptions {
        fresh: false,
        shimmed: true,
        exec_program: Some(&real_bin),
        repo: Some(&repo),
    };

    execute_cached_to_exit_code(&command, &cwd, &options)
}

/// Handle `dejatest shim <install|uninstall|path|status>`.
#[must_use = "propagate the process exit code"]
pub fn handle_action(action: &ShimAction) -> ExitCode {
    let dir = match shim_dir() {
        Ok(dir) => dir,
        Err(err) => {
            err_line(&format!("dejatest: {err}"));
            return ExitCode::from(1);
        }
    };

    match action {
        ShimAction::Path => {
            let _ = writeln!(io::stdout(), "{}", dir.display());
            ExitCode::SUCCESS
        }
        ShimAction::Install => match install_shims(&dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                err_line(&format!("dejatest: failed to install shims: {err}"));
                ExitCode::from(1)
            }
        },
        ShimAction::Uninstall => match uninstall_shims(&dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                err_line(&format!("dejatest: failed to uninstall shims: {err}"));
                ExitCode::from(1)
            }
        },
        ShimAction::Status => {
            print_status(&dir);
            ExitCode::SUCCESS
        }
    }
}

/// Decide conservatively whether a shimmed invocation is safe and useful to cache.
#[must_use]
pub fn should_cache(tool: &str, args: &[OsString]) -> bool {
    should_cache_with_context(tool, args, false, None)
}

#[must_use]
pub fn should_cache_with_context(
    tool: &str,
    args: &[OsString],
    stdin_is_tty: bool,
    pytest_addopts: Option<&str>,
) -> bool {
    if has_any_flag(
        args,
        &[
            "-h",
            "--help",
            "-V",
            "--version",
            "--watch",
            "--watchAll",
            "--watch-all",
            "--ui",
            "--interactive",
        ],
    ) {
        return false;
    }

    match tool {
        "mix" => should_cache_mix(args),
        "cargo" => should_cache_cargo(args),
        "pytest" => should_cache_pytest(args, pytest_addopts),
        "vitest" => should_cache_vitest(args),
        "jest" => should_cache_jest(args),
        "rspec" => should_cache_rspec(args),
        "npm" | "pnpm" | "bun" => should_cache_js_pkg_manager(tool, args, stdin_is_tty),
        _ => false,
    }
}

fn should_cache_mix(args: &[OsString]) -> bool {
    let Some(first) = args.first().and_then(|s| s.to_str()) else {
        return false;
    };
    match first {
        "test" => !has_any_flag(
            &args[1..],
            &["--stale", "--failed", "--listen-on-stdin", "--breakpoints"],
        ),
        "credo" => args.get(1).and_then(|s| s.to_str()) != Some("diff"),
        "precommit" => true,
        _ => false,
    }
}

fn should_cache_cargo(args: &[OsString]) -> bool {
    let rest = if args
        .first()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with('+'))
    {
        &args[1..]
    } else {
        args
    };

    let Some(sub) = rest.first().and_then(|s| s.to_str()) else {
        return false;
    };
    match sub {
        "test" => !has_any_flag(&rest[1..], &["--no-run"]),
        "nextest" => {
            rest.get(1).and_then(|s| s.to_str()) == Some("run")
                && !has_any_flag(&rest[2..], &["--no-run"])
        }
        _ => false,
    }
}

const PYTEST_UNSAFE_FLAGS: &[&str] = &[
    "--pdb",
    "--pdbcls",
    "--trace",
    "-f",
    "--looponfail",
    "--lf",
    "--last-failed",
    "--ff",
    "--failed-first",
    "--sw",
    "--stepwise",
    "--sw-skip",
    "--stepwise-skip",
    "--sw-reset",
    "--stepwise-reset",
    "--cache-clear",
    "--cache-show",
    "--snapshot-update",
    "--junitxml",
    "--junit-xml",
    "--html",
    "--cov-report",
];

fn should_cache_pytest(args: &[OsString], pytest_addopts: Option<&str>) -> bool {
    if has_any_flag(args, PYTEST_UNSAFE_FLAGS) {
        return false;
    }
    if let Some(addopts) = pytest_addopts {
        let extra = split_shell_words(addopts);
        if has_any_flag(&extra, PYTEST_UNSAFE_FLAGS) {
            return false;
        }
    }
    true
}

const VITEST_UNSAFE_FLAGS: &[&str] = &[
    "-w",
    "-u",
    "--update",
    "--update-snapshots",
    "--updateSnapshot",
    "--changed",
    "--lastFailed",
    "--last-failed",
    "--outputFile",
    "--output-file",
];

fn should_cache_vitest(args: &[OsString]) -> bool {
    let first = args.first().and_then(|s| s.to_str());
    if first.is_some_and(|s| !s.starts_with('-') && s != "run") {
        return false;
    }
    if args
        .iter()
        .any(|a| a.to_str().is_some_and(|s| s == "--run=false"))
    {
        return false;
    }
    let explicit_run = first == Some("run")
        || args.iter().any(|a| {
            a.to_str()
                .is_some_and(|s| s == "--run" || s == "--run=true")
        });
    explicit_run && !has_any_flag(args, VITEST_UNSAFE_FLAGS)
}

const JEST_UNSAFE_FLAGS: &[&str] = &[
    "-o",
    "--onlyChanged",
    "--only-changed",
    "--changedSince",
    "--changed-since",
    "--lastCommit",
    "--last-commit",
    "-f",
    "--onlyFailures",
    "--only-failures",
    "-u",
    "--updateSnapshot",
    "--update-snapshot",
    "--clearCache",
    "--clear-cache",
    "--outputFile",
    "--output-file",
];

fn should_cache_jest(args: &[OsString]) -> bool {
    !has_any_flag(args, JEST_UNSAFE_FLAGS)
}

fn should_cache_rspec(args: &[OsString]) -> bool {
    if has_any_flag(args, &["-v", "-n", "-o", "--out", "--init"]) {
        return false;
    }
    // Ruby's OptionParser resolves unique prefixes (e.g. `--only`, `--next`, `--bis`).
    !args.iter().any(|arg| {
        arg.to_str().is_some_and(|s| {
            s.starts_with("--on") || s.starts_with("--ne") || s.starts_with("--bi")
        })
    })
}

fn should_cache_js_pkg_manager(tool: &str, args: &[OsString], stdin_is_tty: bool) -> bool {
    if stdin_is_tty {
        return false;
    }

    let is_test_cmd = matches!(
        (
            tool,
            args.first().and_then(|s| s.to_str()),
            args.get(1).and_then(|s| s.to_str()),
        ),
        ("bun", Some("test"), _)
            | ("npm" | "pnpm", Some("test" | "t"), _)
            | ("npm" | "pnpm" | "bun", Some("run"), Some("test"))
    );
    if !is_test_cmd {
        return false;
    }

    !has_any_flag(args, &["--reporter-outfile"])
        && !has_any_flag(args, JEST_UNSAFE_FLAGS)
        && !has_any_flag(args, VITEST_UNSAFE_FLAGS)
        && !has_any_flag(args, PYTEST_UNSAFE_FLAGS)
}

fn has_any_flag(args: &[OsString], flags: &[&str]) -> bool {
    args.iter().any(|arg| {
        let Some(s) = arg.to_str() else {
            return false;
        };
        flags.iter().any(|&flag| {
            s == flag
                || (flag.starts_with("--")
                    && s.strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('=') || rest.starts_with('.')))
        })
    })
}

/// Minimal quote-aware word splitter for env vars like `PYTEST_ADDOPTS`.
fn split_shell_words(input: &str) -> Vec<OsString> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => quote = None,
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            Some('"') | None if ch == '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    words.push(OsString::from(std::mem::take(&mut cur)));
                }
            }
            Some(_) | None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        words.push(OsString::from(cur));
    }
    words
}

fn snapshot_update_env_active() -> bool {
    SNAPSHOT_UPDATE_ENV_VARS.iter().any(|&name| {
        env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0" && v != "no" && v != "false")
    })
}

fn all_shim_names() -> impl Iterator<Item = &'static str> {
    SUPPORTED_SHIMS
        .iter()
        .chain(PASSTHROUGH_PATH_SHIMS.iter())
        .copied()
}

fn load_visited_paths() -> Vec<PathBuf> {
    env::var_os(SHIM_VISITED_ENV_VAR)
        .map(|raw| env::split_paths(&raw).collect())
        .unwrap_or_default()
}

fn push_unique_path(list: &mut Vec<PathBuf>, path: PathBuf) {
    if !list.iter().any(|existing| same_file(existing, &path)) {
        list.push(path);
    }
}

fn strip_shim_dirs_from_path(
    cwd: &Path,
    self_exe: &Path,
    argv0: Option<&OsStr>,
) -> Option<OsString> {
    let path_env = env::var_os("PATH")?;
    let mut skip_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = shim_dir() {
        skip_dirs.push(dir);
    }
    if let Some(arg0) = argv0 {
        let p = Path::new(arg0);
        if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            skip_dirs.push(cwd.join(parent));
        }
    }

    let kept: Vec<PathBuf> = env::split_paths(&path_env)
        .filter(|dir| {
            let abs = cwd.join(dir);
            if skip_dirs.iter().any(|s| same_file(&abs, s)) {
                return false;
            }
            let mix_candidate = abs.join("mix");
            !same_file(&mix_candidate, self_exe)
        })
        .collect();

    env::join_paths(kept).ok()
}

pub fn shim_dir() -> io::Result<PathBuf> {
    if let Some(override_dir) = env::var_os(SHIM_DIR_ENV_VAR)
        && !override_dir.is_empty()
    {
        return Ok(PathBuf::from(override_dir));
    }
    if let Some(xdg) = env::var_os("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("dejatest").join("shims"));
    }
    let home = env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("dejatest")
        .join("shims"))
}

fn read_manifest_target(dir: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(dir.join(MANIFEST_FILE)).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Returns true only if `path` is a symlink owned by `dejatest` (resolves to
/// `current_exe`, matches the recorded install manifest target, or points to an
/// exact `dejatest` / `dejatest.exe` filename).
fn is_dejatest_owned_symlink(
    path: &Path,
    current_exe: Option<&Path>,
    manifest_target: Option<&Path>,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    if let Some(exe) = current_exe
        && same_file(path, exe)
    {
        return true;
    }
    let Ok(target) = fs::read_link(path) else {
        return false;
    };
    if let Some(recorded) = manifest_target
        && target == recorded
    {
        return true;
    }
    target
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name == "dejatest" || name == "dejatest.exe")
}

#[cfg(unix)]
fn install_shims(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::symlink;

    let exe = env::current_exe()?;
    fs::create_dir_all(dir)?;
    let manifest_target = read_manifest_target(dir);

    let names: Vec<&str> = all_shim_names().collect();
    for &tool in &names {
        let link_path = dir.join(tool);
        match fs::symlink_metadata(&link_path) {
            Ok(_)
                if is_dejatest_owned_symlink(
                    &link_path,
                    Some(&exe),
                    manifest_target.as_deref(),
                ) => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to overwrite existing non-dejatest entry {}",
                        link_path.display()
                    ),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }

    for &tool in &names {
        let link_path = dir.join(tool);
        if fs::symlink_metadata(&link_path).is_ok() {
            fs::remove_file(&link_path)?;
        }
        symlink(&exe, &link_path)?;
    }
    let _ = fs::write(dir.join(MANIFEST_FILE), format!("{}\n", exe.display()));

    let mut out = io::stdout();
    let _ = writeln!(out, "Installed {} shims in {}", names.len(), dir.display());
    if !shim_dir_precedes_tools(dir) {
        let _ = writeln!(out, "Add to the front of your shell PATH:");
        let _ = writeln!(out, "  export PATH=\"{}:$PATH\"", dir.display());
    }
    Ok(())
}

#[cfg(not(unix))]
fn install_shims(_dir: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "PATH shims are currently supported on Unix systems only",
    ))
}

fn uninstall_shims(dir: &Path) -> io::Result<()> {
    let exe = env::current_exe().ok();
    let manifest_target = read_manifest_target(dir);
    let mut removed = 0usize;
    for tool in all_shim_names() {
        let link_path = dir.join(tool);
        if is_dejatest_owned_symlink(&link_path, exe.as_deref(), manifest_target.as_deref()) {
            fs::remove_file(&link_path)?;
            removed += 1;
        }
    }
    let _ = fs::remove_file(dir.join(MANIFEST_FILE));
    let _ = fs::remove_dir(dir);
    let _ = writeln!(
        io::stdout(),
        "Removed {removed} shims from {}",
        dir.display()
    );
    Ok(())
}

fn print_status(dir: &Path) {
    let exe = env::current_exe().ok();
    let manifest_target = read_manifest_target(dir);
    let mut out = io::stdout();
    let on_path = shim_dir_on_path(dir);
    let active_first = shim_dir_precedes_tools(dir);
    let path_label = if active_first {
        "yes"
    } else if on_path {
        "yes (warning: appears after other PATH directories)"
    } else {
        "no"
    };

    let _ = writeln!(out, "Shim directory: {}", dir.display());
    let _ = writeln!(out, "On PATH:        {path_label}");

    let mut installed = Vec::new();
    let mut broken = Vec::new();
    for tool in all_shim_names() {
        let link_path = dir.join(tool);
        if is_dejatest_owned_symlink(&link_path, exe.as_deref(), manifest_target.as_deref()) {
            if link_path.exists() {
                installed.push(tool);
            } else {
                broken.push(tool);
            }
        }
    }

    if installed.is_empty() {
        let _ = writeln!(out, "Installed:      none");
    } else {
        let _ = writeln!(out, "Installed:      {}", installed.join(", "));
    }
    if !broken.is_empty() {
        let _ = writeln!(out, "Broken links:   {}", broken.join(", "));
    }
}

fn shim_dir_on_path(dir: &Path) -> bool {
    env::var_os("PATH")
        .is_some_and(|path_env| env::split_paths(&path_env).any(|p| same_file(&p, dir)))
}

fn shim_dir_precedes_tools(dir: &Path) -> bool {
    let Some(path_env) = env::var_os("PATH") else {
        return false;
    };
    let entries: Vec<PathBuf> = env::split_paths(&path_env).collect();
    let Some(shim_idx) = entries.iter().position(|p| same_file(p, dir)) else {
        return false;
    };
    for earlier in &entries[..shim_idx] {
        if all_shim_names().any(|tool| earlier.join(tool).is_file()) {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn exec_passthrough(
    real_bin: &Path,
    args: &[OsString],
    visited: &[PathBuf],
    next_depth: usize,
    override_path: Option<&OsStr>,
) -> ExitCode {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new(real_bin);
    cmd.args(args)
        .env(SHIM_DEPTH_ENV_VAR, next_depth.to_string());
    if let Ok(joined) = env::join_paths(visited) {
        cmd.env(SHIM_VISITED_ENV_VAR, joined);
    }
    if let Some(path) = override_path {
        cmd.env("PATH", path);
    }
    let err = cmd.exec();
    err_line(&format!(
        "dejatest: failed to exec `{}`: {err}",
        real_bin.display()
    ));
    match err.kind() {
        io::ErrorKind::NotFound => ExitCode::from(127),
        io::ErrorKind::PermissionDenied => ExitCode::from(126),
        _ => ExitCode::from(1),
    }
}

#[cfg(not(unix))]
fn exec_passthrough(
    real_bin: &Path,
    args: &[OsString],
    visited: &[PathBuf],
    next_depth: usize,
    override_path: Option<&OsStr>,
) -> ExitCode {
    let mut cmd = Command::new(real_bin);
    cmd.args(args)
        .env(SHIM_DEPTH_ENV_VAR, next_depth.to_string());
    if let Ok(joined) = env::join_paths(visited) {
        cmd.env(SHIM_VISITED_ENV_VAR, joined);
    }
    if let Some(path) = override_path {
        cmd.env("PATH", path);
    }
    match cmd.status() {
        Ok(status) => exit_code_from_i32(status.code().unwrap_or(1)),
        Err(err) => {
            err_line(&format!(
                "dejatest: failed to run `{}`: {err}",
                real_bin.display()
            ));
            ExitCode::from(1)
        }
    }
}

fn err_line(msg: &str) {
    let _ = writeln!(io::stderr(), "{msg}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_vec(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    const RULE_CASES: &[(&str, &str, &[&str], bool)] = &[
        ("mix test cached", "mix", &["test"], true),
        ("mix precommit cached", "mix", &["precommit"], true),
        ("mix credo cached", "mix", &["credo", "--strict"], true),
        (
            "mix credo diff skipped",
            "mix",
            &["credo", "diff", "main"],
            false,
        ),
        (
            "mix test --stale skipped",
            "mix",
            &["test", "--stale"],
            false,
        ),
        (
            "mix test --failed skipped",
            "mix",
            &["test", "--failed"],
            false,
        ),
        (
            "mix test --breakpoints skipped",
            "mix",
            &["test", "--breakpoints"],
            false,
        ),
        ("mix phx.server skipped", "mix", &["phx.server"], false),
        ("cargo test cached", "cargo", &["test", "--locked"], true),
        (
            "cargo +nightly test cached",
            "cargo",
            &["+nightly", "test"],
            true,
        ),
        (
            "cargo test --no-run skipped",
            "cargo",
            &["test", "--no-run"],
            false,
        ),
        (
            "cargo nextest run cached",
            "cargo",
            &["nextest", "run"],
            true,
        ),
        ("pytest cached", "pytest", &["tests/"], true),
        ("pytest --pdb skipped", "pytest", &["--pdb"], false),
        ("pytest --trace skipped", "pytest", &["--trace"], false),
        ("pytest -f skipped", "pytest", &["-f"], false),
        (
            "pytest --cache-clear skipped",
            "pytest",
            &["--cache-clear"],
            false,
        ),
        ("pytest --sw-skip skipped", "pytest", &["--sw-skip"], false),
        (
            "pytest --junitxml skipped",
            "pytest",
            &["--junitxml=out.xml"],
            false,
        ),
        ("vitest bare watch skipped", "vitest", &[], false),
        ("vitest run cached", "vitest", &["run"], true),
        ("vitest --run cached", "vitest", &["--run"], true),
        (
            "vitest --run=false skipped",
            "vitest",
            &["--run=false"],
            false,
        ),
        ("vitest run -w skipped", "vitest", &["run", "-w"], false),
        (
            "vitest bench --run skipped",
            "vitest",
            &["bench", "--run"],
            false,
        ),
        (
            "vitest run --changed skipped",
            "vitest",
            &["run", "--changed"],
            false,
        ),
        (
            "vitest per-reporter outputFile skipped",
            "vitest",
            &["run", "--outputFile.junit=o.xml"],
            false,
        ),
        ("jest cached", "jest", &["--ci"], true),
        (
            "jest --onlyFailures skipped",
            "jest",
            &["--onlyFailures"],
            false,
        ),
        (
            "jest --update-snapshot skipped",
            "jest",
            &["--update-snapshot"],
            false,
        ),
        (
            "jest --clearCache skipped",
            "jest",
            &["--clearCache"],
            false,
        ),
        ("rspec cached", "rspec", &["spec/"], true),
        ("rspec -n skipped", "rspec", &["-n"], false),
        (
            "rspec --out skipped",
            "rspec",
            &["--out", "report.txt"],
            false,
        ),
        ("rspec --only abbrev skipped", "rspec", &["--only"], false),
        ("rspec --next abbrev skipped", "rspec", &["--next"], false),
        ("rspec --bis abbrev skipped", "rspec", &["--bis"], false),
        ("rspec --init skipped", "rspec", &["--init"], false),
        ("npm test cached non-tty", "npm", &["test"], true),
        (
            "npm test forwarded --onlyFailures skipped",
            "npm",
            &["test", "--", "--onlyFailures"],
            false,
        ),
        (
            "pnpm test forwarded --update-snapshot skipped",
            "pnpm",
            &["test", "--", "--update-snapshot"],
            false,
        ),
        ("bun test cached", "bun", &["test"], true),
        (
            "bun test --reporter-outfile skipped",
            "bun",
            &["test", "--reporter-outfile=x.xml"],
            false,
        ),
        ("bun t skipped", "bun", &["t"], false),
        ("unknown tool skipped", "unknown", &["test"], false),
    ];

    #[test]
    fn shim_detection_and_caching_rules() {
        assert_eq!(detect_shimmed_tool(Some(OsStr::new("dejatest"))), None);
        assert_eq!(
            detect_shimmed_tool(Some(OsStr::new("/usr/local/bin/dejatest-linux-x64"))),
            None
        );
        assert_eq!(detect_shimmed_tool(Some(OsStr::new("dt"))), None);
        assert_eq!(
            detect_shimmed_tool(Some(OsStr::new("/tmp/shims/mix"))).as_deref(),
            Some("mix")
        );
        assert_eq!(
            detect_shimmed_tool(Some(OsStr::new("/tmp/shims/iex"))).as_deref(),
            Some("iex")
        );

        for (label, tool, args, expected) in RULE_CASES {
            assert_eq!(
                should_cache(tool, &os_vec(args)),
                *expected,
                "case: {label}"
            );
        }

        assert!(!should_cache_with_context(
            "npm",
            &os_vec(&["test"]),
            true,
            None
        ));
        assert!(!should_cache_with_context(
            "pytest",
            &os_vec(&["tests/"]),
            false,
            Some("--lf")
        ));
        assert!(!should_cache_with_context(
            "pytest",
            &os_vec(&["tests/"]),
            false,
            Some(r#"--junitxml="my dir/out.xml""#)
        ));
        assert!(!should_cache_with_context(
            "pytest",
            &os_vec(&["tests/"]),
            false,
            Some(r#""--lf""#)
        ));
    }
}
