use std::env;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::config::{
    CONFIG_FILE_NAME, ConfigDigests, EffectiveConfig, LOCAL_CONFIG_DISPLAY_LABEL, RepoConfig,
    hash_extra_files, hash_in_repo_program, resolve_scopes,
};
use crate::explain::{
    MAX_DIRTY_PATHS_DISPLAYED, format_cache_header, format_duration, format_key_context,
};
use crate::git::{GitRepo, TreeHash, sanitize_terminal_text};
use crate::history::{
    LastPassWrite, build_last_pass_record, compute_last_pass_id, describe_miss_reason,
    generate_record_salt,
};
use crate::key::{
    CacheKey, CacheKeyInput, ProgramIdentity, collect_env_with_overrides, resolve_program_for_key,
};
use crate::runner::{
    ACTIVE_ENV_VAR, DEFAULT_MAX_CAPTURE_BYTES, OutputLog, run_command, run_command_with_sinks,
};
use crate::stats::{EventLog, RunEvent};
use crate::store::{CacheEntry, CacheError, CacheStore, LoadOutcome, unix_now_secs};

const MAX_KEY_RECOMPUTE_ATTEMPTS: usize = 4;

/// Environment variable that forces a fresh run and replaces the cached entry.
pub const FRESH_ENV_VAR: &str = "DEJATEST_FRESH";

/// Environment variable that bypasses caching completely for a single invocation.
pub const DISABLE_ENV_VAR: &str = "DEJATEST_DISABLE";

/// Environment variable that prints cache decisions and dirty-tree paths to stderr.
pub const VERBOSE_ENV_VAR: &str = "DEJATEST_VERBOSE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Hit,
    MissStored,
    FreshStored,
    Failed,
    DirtyTree,
    Interrupted,
    Truncated,
    Uncached,
}

#[derive(Debug)]
pub struct CachedRunReport {
    pub exit_code: i32,
    pub outcome: RunOutcome,
    pub forced: bool,
    pub duration: Duration,
    pub saved: Duration,
}

/// Options controlling how [`execute_cached`] runs.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub fresh: bool,
    pub verbose: bool,
    pub scopes: Vec<OsString>,
}

pub(crate) struct RunSnapshot {
    pub(crate) tree: TreeHash,
    pub(crate) missing_files: Vec<PathBuf>,
    pub(crate) effective: EffectiveConfig,
    pub(crate) config_digests: ConfigDigests,
    pub(crate) extra_files_hash: Option<String>,
    pub(crate) scopes: Vec<PathBuf>,
    pub(crate) external_scope_symlinks: Vec<(PathBuf, PathBuf)>,
    pub(crate) env_snapshot: Vec<(OsString, Option<OsString>)>,
    pub(crate) resolved_program: Option<ProgramIdentity>,
    pub(crate) program_content_hash: Option<String>,
    pub(crate) key_context: String,
    pub(crate) key: CacheKey,
}

pub(crate) enum SnapshotPrep {
    Ready(Box<RunSnapshot>),
    DisabledByRule {
        disabled_by: Vec<String>,
        matched_rules: Vec<String>,
        config_digests: ConfigDigests,
    },
}

enum LockStep {
    Hit {
        entry: Box<CacheEntry>,
        key_context: String,
    },
    DisabledByRule {
        disabled_by: Vec<String>,
        matched_rules: Vec<String>,
    },
    Uncached {
        reason: Option<String>,
        verbose_only: bool,
    },
    Run {
        lock: File,
        snapshot: Box<RunSnapshot>,
        expired: Option<(u64, Duration)>,
    },
}

/// Execute `command` in `cwd` using the repository's shared worktree cache.
///
/// Falls back to running `command` directly uncached when disabled via
/// `DEJATEST_DISABLE`, nested inside a `dejatest` run (`DEJATEST_ACTIVE`),
/// outside a supported git repo, on invalid config/`--scope`, or when the
/// cache directory is not writable.
pub fn execute_cached(
    command: &[OsString],
    cwd: &Path,
    options: &RunOptions,
) -> Result<CachedRunReport, CacheError> {
    let verbose = options.verbose || env_flag_enabled(VERBOSE_ENV_VAR);

    if env_flag_enabled(DISABLE_ENV_VAR) {
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached (disabled via {DISABLE_ENV_VAR})"
            );
        }
        return run_uncached(command, cwd, None);
    }
    if env::var_os(ACTIVE_ENV_VAR).is_some() {
        if verbose {
            let _ = writeln!(io::stderr(), "dejatest: not cached (nested dejatest run)");
        }
        return run_uncached(command, cwd, None);
    }

    let fresh = options.fresh || env_flag_enabled(FRESH_ENV_VAR);
    let repo = match GitRepo::discover(cwd) {
        Ok(r) => r,
        Err(err) => {
            let reason = err.to_string();
            return run_uncached(command, cwd, Some(&reason));
        }
    };

    let store = CacheStore::for_common_dir(&repo.common_dir);
    let event_log = EventLog::for_common_dir(&repo.common_dir);
    let compute_state = || prepare_run_snapshot(&repo, command, cwd, &options.scopes, verbose);

    let (mut lock, snapshot, expired) = match prepare_locked_run(&store, fresh, &compute_state) {
        LockStep::Hit { entry, key_context } => {
            let ctx = verbose.then_some(key_context.as_str());
            return replay_and_log(&event_log, &repo.rel_cwd, command, &entry, ctx);
        }
        LockStep::DisabledByRule {
            disabled_by,
            matched_rules,
        } => {
            if verbose {
                let msg = format_disabled_by_rule_notice(&disabled_by, &matched_rules);
                let _ = writeln!(io::stderr(), "{msg}");
            }
            return run_uncached(command, cwd, None);
        }
        LockStep::Uncached {
            reason,
            verbose_only,
        } => {
            let shown = reason.as_deref().filter(|_| !verbose_only || verbose);
            return run_uncached_logged(&event_log, &repo.rel_cwd, command, cwd, shown, fresh);
        }
        LockStep::Run {
            lock,
            snapshot,
            expired,
        } => (lock, snapshot, expired),
    };

    if verbose {
        let reason = describe_miss_reason(&repo, &store, command, &snapshot, fresh, expired);
        let _ = writeln!(io::stderr(), "dejatest: miss ({reason})");
    }

    let res = run_command(command, cwd)?;
    let compute_post_state = || prepare_run_snapshot(&repo, command, cwd, &options.scopes, false);
    let outcome = finalize_run_storage(
        &repo,
        &store,
        command,
        &snapshot,
        &compute_post_state,
        fresh,
        verbose,
        res.exit_code,
        res.duration,
        res.interrupted,
        res.output,
    );
    let uncacheable = matches!(
        outcome,
        RunOutcome::DirtyTree | RunOutcome::Truncated | RunOutcome::Failed
    );
    set_lock_uncacheable_marker(&mut lock, uncacheable.then_some(&snapshot.key));
    drop(lock);

    let report = CachedRunReport {
        exit_code: res.exit_code,
        outcome,
        forced: fresh,
        duration: res.duration,
        saved: Duration::ZERO,
    };
    record_event(&event_log, &repo.rel_cwd, command, &report);
    Ok(report)
}

pub(crate) fn prepare_run_snapshot(
    repo: &GitRepo,
    command: &[OsString],
    cwd: &Path,
    raw_scopes: &[OsString],
    verbose: bool,
) -> Result<SnapshotPrep, String> {
    let loaded =
        RepoConfig::load_for_repo(&repo.work_tree, &repo.common_dir).map_err(|e| e.to_string())?;
    let effective = loaded
        .config
        .resolve_for_run(&repo.rel_cwd, command, !raw_scopes.is_empty())
        .map_err(|e| e.to_string())?;
    if effective.is_cache_disabled() {
        return Ok(SnapshotPrep::DisabledByRule {
            disabled_by: effective.cache_disabled_by,
            matched_rules: effective.matched_rules,
            config_digests: loaded.digests,
        });
    }
    let resolved_scopes =
        resolve_scopes(raw_scopes, &effective.scope, repo).map_err(|e| e.to_string())?;
    let scopes = resolved_scopes.paths;
    let external_scope_symlinks = resolved_scopes.external_symlinks;
    let tree = repo
        .tree_hash_filtered(&scopes, &effective.ignore)
        .map_err(|e| e.to_string())?;
    let extra_files =
        hash_extra_files(&repo.work_tree, &effective.files).map_err(|e| e.to_string())?;
    let env_snapshot = collect_env_with_overrides(&effective.env, &effective.rule_env_exact);
    let key_context = if verbose {
        format_key_context(
            &repo.rel_cwd,
            &scopes,
            &effective.matched_rules,
            &env_snapshot,
            &effective.env,
            &extra_files.missing,
        )
    } else {
        String::new()
    };
    let resolved_program: Option<ProgramIdentity> = command
        .first()
        .and_then(|prog| resolve_program_for_key(prog, cwd, &repo.work_tree));
    let filtered = !scopes.is_empty() || effective.ignore.iter().any(|r| !r.negated);
    let program_canonical_rel = resolved_program
        .as_ref()
        .filter(|p| filtered && p.canonical.is_relative())
        .map(|p| p.canonical.clone());
    let program_content_hash = match &program_canonical_rel {
        Some(rel) => hash_in_repo_program(&repo.work_tree, rel).map_err(|e| e.to_string())?,
        None => None,
    };
    let env_patterns = effective.env_patterns();
    let key = CacheKey::compute(CacheKeyInput {
        tree_hash: &tree,
        rel_cwd: &repo.rel_cwd,
        command,
        resolved_program: resolved_program.as_ref(),
        env: env_snapshot.clone(),
        env_patterns: &env_patterns,
        scopes: &scopes,
        external_scope_symlinks: &external_scope_symlinks,
        ignores: &effective.ignore,
        extra_files_hash: extra_files.digest.as_deref(),
        program_content_hash: program_content_hash.as_deref(),
    });
    Ok(SnapshotPrep::Ready(Box::new(RunSnapshot {
        tree,
        missing_files: extra_files.missing,
        effective,
        config_digests: loaded.digests,
        extra_files_hash: extra_files.digest,
        scopes,
        external_scope_symlinks,
        env_snapshot,
        resolved_program,
        program_content_hash,
        key_context,
        key,
    })))
}

/// Convert a process exit code to [`ExitCode`], mapping values outside `0..=255`
/// to `1` so non-zero failures never silently become `0`.
#[must_use = "propagate the process exit code"]
pub fn exit_code_from_i32(code: i32) -> ExitCode {
    if code == 0 {
        ExitCode::SUCCESS
    } else if let Ok(byte) = u8::try_from(code) {
        ExitCode::from(byte)
    } else {
        ExitCode::from(1)
    }
}

/// Run [`execute_cached`] and convert any error into a fallible stderr message
/// and standard POSIX [`ExitCode`].
#[must_use = "propagate the process exit code"]
pub fn execute_cached_to_exit_code(
    command: &[OsString],
    cwd: &Path,
    options: &RunOptions,
) -> ExitCode {
    match execute_cached(command, cwd, options) {
        Ok(report) => exit_code_from_i32(report.exit_code),
        Err(CacheError::Run(err)) => {
            let _ = writeln!(io::stderr(), "dejatest: {err}");
            ExitCode::from(err.exit_code())
        }
        Err(err) => {
            let _ = writeln!(io::stderr(), "dejatest: {err}");
            ExitCode::from(1)
        }
    }
}

fn format_disabled_by_rule_notice(disabled_by: &[String], matched_rules: &[String]) -> String {
    if matched_rules == disabled_by {
        format!(
            "dejatest: not cached (disabled by rule: {})",
            disabled_by.join("; ")
        )
    } else {
        format!(
            "dejatest: not cached (disabled by rule: {}; rules: {})",
            disabled_by.join("; "),
            matched_rules.join("; ")
        )
    }
}

fn unwrap_snapshot_prep(res: Result<SnapshotPrep, String>) -> Result<Box<RunSnapshot>, LockStep> {
    match res {
        Ok(SnapshotPrep::Ready(s)) => Ok(s),
        Ok(SnapshotPrep::DisabledByRule {
            disabled_by,
            matched_rules,
            ..
        }) => Err(LockStep::DisabledByRule {
            disabled_by,
            matched_rules,
        }),
        Err(err) => Err(LockStep::Uncached {
            reason: Some(err),
            verbose_only: false,
        }),
    }
}

fn prepare_locked_run(
    store: &CacheStore,
    fresh: bool,
    compute_state: &impl Fn() -> Result<SnapshotPrep, String>,
) -> LockStep {
    let mut snapshot = match unwrap_snapshot_prep(compute_state()) {
        Ok(s) => s,
        Err(step) => return step,
    };

    for attempt in 0..MAX_KEY_RECOMPUTE_ATTEMPTS {
        // Fast path: serve existing entry without touching the lock.
        if !fresh
            && let LoadOutcome::Hit(entry) =
                store.load_with_status(&snapshot.key, snapshot.effective.max_age)
        {
            return LockStep::Hit {
                entry: Box::new(entry),
                key_context: snapshot.key_context,
            };
        }

        // Serialize concurrent identical misses via advisory stripe lock.
        let (mut lock, waited) =
            match store.acquire_lock(&snapshot.key, &snapshot.tree, io::stderr()) {
                Ok(pair) => pair,
                Err(err) => {
                    return LockStep::Uncached {
                        reason: Some(err.to_string()),
                        verbose_only: false,
                    };
                }
            };

        if waited {
            // Re-hash and re-resolve config, files, and executable identity after
            // waiting in case inputs changed while blocked on another agent's run.
            let next_snapshot = match unwrap_snapshot_prep(compute_state()) {
                Ok(s) => s,
                Err(step) => {
                    drop(lock);
                    return step;
                }
            };
            if next_snapshot.key != snapshot.key {
                drop(lock);
                snapshot = next_snapshot;
                if attempt + 1 == MAX_KEY_RECOMPUTE_ATTEMPTS {
                    return LockStep::Uncached {
                        reason: Some("inputs kept changing while waiting for cache lock".into()),
                        verbose_only: true,
                    };
                }
                continue;
            }
            snapshot = next_snapshot;
        }

        // Re-check after acquiring the lock: another agent may have just stored it.
        let expired = if fresh {
            None
        } else {
            match store.load_with_status(&snapshot.key, snapshot.effective.max_age) {
                LoadOutcome::Hit(entry) => {
                    drop(lock);
                    return LockStep::Hit {
                        entry: Box::new(entry),
                        key_context: snapshot.key_context,
                    };
                }
                LoadOutcome::Expired { age_ms, limit } => Some((age_ms, limit)),
                LoadOutcome::Miss => None,
            }
        };

        // If the previous holder of this exact key marked it uncacheable
        // (failed, dirty tree, or truncated output), drop the lock and run
        // uncached so parallel agents do not serialize uncacheable suites. For
        // stripe collisions or interrupted holders, keep the lock and lead the run.
        if waited && !fresh && lock_marked_uncacheable(&mut lock, &snapshot.key) {
            drop(lock);
            let reason = if snapshot.key_context.is_empty() {
                "previous run for this key was not cacheable".into()
            } else {
                format!(
                    "previous run for this key was not cacheable; {}",
                    snapshot.key_context
                )
            };
            return LockStep::Uncached {
                reason: Some(reason),
                verbose_only: true,
            };
        }

        return LockStep::Run {
            lock,
            snapshot,
            expired,
        };
    }

    LockStep::Uncached {
        reason: Some("inputs kept changing while waiting for cache lock".into()),
        verbose_only: true,
    }
}

#[must_use]
pub fn env_flag_enabled(name: &str) -> bool {
    env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0" && v != "false")
}

fn run_uncached_logged(
    log: &EventLog,
    rel_cwd: &Path,
    command: &[OsString],
    cwd: &Path,
    reason: Option<&str>,
    forced: bool,
) -> Result<CachedRunReport, CacheError> {
    let mut report = run_uncached(command, cwd, reason)?;
    report.forced = forced;
    if report.outcome == RunOutcome::Uncached && report.exit_code != 0 {
        report.outcome = RunOutcome::Failed;
    }
    record_event(log, rel_cwd, command, &report);
    Ok(report)
}

fn replay_and_log(
    log: &EventLog,
    rel_cwd: &Path,
    command: &[OsString],
    entry: &CacheEntry,
    verbose_context: Option<&str>,
) -> Result<CachedRunReport, CacheError> {
    let report = replay_hit(entry, verbose_context)?;
    record_event(log, rel_cwd, command, &report);
    Ok(report)
}

fn record_event(log: &EventLog, rel_cwd: &Path, command: &[OsString], report: &CachedRunReport) {
    let event = RunEvent::new(
        report.outcome,
        report.forced,
        rel_cwd,
        command,
        report.exit_code,
        report.duration,
        report.saved,
    );
    let _ = log.append(&event);
}

fn lock_marked_uncacheable(lock: &mut File, key: &CacheKey) -> bool {
    if lock.seek(SeekFrom::Start(0)).is_err() {
        return false;
    }
    let mut marker = String::new();
    if lock.read_to_string(&mut marker).is_err() {
        return false;
    }
    marker.trim() == key.as_str()
}

fn set_lock_uncacheable_marker(lock: &mut File, key: Option<&CacheKey>) {
    if lock.seek(SeekFrom::Start(0)).is_err() || lock.set_len(0).is_err() {
        return;
    }
    if let Some(key) = key {
        let _ = writeln!(lock, "{}", key.as_str());
        let _ = lock.flush();
    }
}

fn invalidate_stale_entry(store: &CacheStore, key: &CacheKey) {
    if let Err(err) = store.remove(key) {
        let _ = writeln!(
            io::stderr(),
            "dejatest: warning: failed to invalidate stale cache entry: {err}"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_run_storage(
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    snapshot: &RunSnapshot,
    compute_state: &impl Fn() -> Result<SnapshotPrep, String>,
    fresh: bool,
    verbose: bool,
    exit_code: i32,
    duration: Duration,
    interrupted: bool,
    output: OutputLog,
) -> RunOutcome {
    if interrupted {
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached (interrupted; {})",
                snapshot.key_context
            );
        }
        return RunOutcome::Interrupted;
    }
    if exit_code != 0 {
        invalidate_stale_entry(store, &snapshot.key);
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached (exit {exit_code}; {})",
                snapshot.key_context
            );
        }
        return RunOutcome::Failed;
    }
    if output.is_truncated() {
        invalidate_stale_entry(store, &snapshot.key);
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached (output exceeded {} MiB; {})",
                DEFAULT_MAX_CAPTURE_BYTES / (1024 * 1024),
                snapshot.key_context
            );
        }
        return RunOutcome::Truncated;
    }

    // Recompute the full snapshot (re-resolving scopes, symlinks, executable
    // identity, config, tree, and extra files) so any mid-run mutation prevents
    // storing a mismatched result.
    let after_res = compute_state();
    let unchanged = matches!(
        &after_res,
        Ok(SnapshotPrep::Ready(after))
            if after.key == snapshot.key && after.config_digests == snapshot.config_digests
    );

    if unchanged {
        let entry = CacheEntry::from_run(&snapshot.tree, exit_code, duration, output);
        let last_id = compute_last_pass_id(&repo.rel_cwd, command);
        let salt = generate_record_salt();
        let last_record = build_last_pass_record(snapshot, &salt);
        match store.store_with_last_pass(
            &snapshot.key,
            &entry,
            LastPassWrite {
                id: &last_id,
                record: &last_record,
                env_snapshot: &snapshot.env_snapshot,
            },
        ) {
            Ok(()) => {
                if verbose {
                    let dur = format_duration(duration);
                    let _ = writeln!(
                        io::stderr(),
                        "dejatest: stored (tree {}, {dur}, exit 0; {})",
                        snapshot.tree.short(),
                        snapshot.key_context
                    );
                }
                if fresh {
                    RunOutcome::FreshStored
                } else {
                    RunOutcome::MissStored
                }
            }
            Err(err) => {
                let _ = writeln!(io::stderr(), "dejatest: warning: {err}");
                invalidate_stale_entry(store, &snapshot.key);
                RunOutcome::Uncached
            }
        }
    } else {
        invalidate_stale_entry(store, &snapshot.key);
        if verbose {
            let detail = describe_dirty_inputs(repo, snapshot, &after_res);
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached ({detail}; {})",
                snapshot.key_context
            );
        }
        RunOutcome::DirtyTree
    }
}

fn describe_dirty_inputs(
    repo: &GitRepo,
    before: &RunSnapshot,
    after_res: &Result<SnapshotPrep, String>,
) -> String {
    let after = match after_res {
        Ok(SnapshotPrep::Ready(s)) => s,
        Ok(SnapshotPrep::DisabledByRule { config_digests, .. }) => {
            let mut changed = Vec::new();
            if config_digests.repo != before.config_digests.repo {
                changed.push(CONFIG_FILE_NAME);
            }
            if config_digests.local != before.config_digests.local {
                changed.push(LOCAL_CONFIG_DISPLAY_LABEL);
            }
            return if changed.is_empty() {
                "disabled by rule during run".into()
            } else {
                format!("dirty tree: {}", changed.join(", "))
            };
        }
        Err(err) => return format!("dirty inputs: {}", sanitize_terminal_text(err)),
    };

    let mut items: Vec<String> = Vec::new();
    let mut extra = 0usize;
    let mut tree_included_config = false;
    if after.tree != before.tree {
        match repo.diff_tree_paths(&before.tree, &after.tree, MAX_DIRTY_PATHS_DISPLAYED) {
            Ok(diff) if !diff.paths.is_empty() => {
                items.extend(diff.paths);
                extra = diff.extra;
                tree_included_config = diff.includes_config;
            }
            _ => items.push("working tree changed".into()),
        }
    }

    let mut push_item = |label: &str| {
        if items.len() < MAX_DIRTY_PATHS_DISPLAYED {
            items.push(label.to_string());
        } else {
            extra += 1;
        }
    };

    if after.config_digests.repo != before.config_digests.repo && !tree_included_config {
        push_item(CONFIG_FILE_NAME);
    }
    if after.config_digests.local != before.config_digests.local {
        push_item(LOCAL_CONFIG_DISPLAY_LABEL);
    }
    if after.extra_files_hash != before.extra_files_hash {
        push_item("configured files");
    }
    if after.scopes != before.scopes
        || after.external_scope_symlinks != before.external_scope_symlinks
    {
        push_item("scope target");
    }
    if items.is_empty() {
        return "executable changed during run".into();
    }

    let mut joined = items.join(", ");
    if extra > 0 {
        let _ = write!(joined, " (+{extra} more)");
    }
    format!("dirty tree: {joined}")
}

fn run_uncached(
    command: &[OsString],
    cwd: &Path,
    reason: Option<&str>,
) -> Result<CachedRunReport, CacheError> {
    if let Some(reason) = reason {
        let _ = writeln!(
            io::stderr(),
            "dejatest: running uncached ({})",
            sanitize_terminal_text(reason)
        );
    }
    let res = run_command_with_sinks(command, cwd, 0, io::stdout(), io::stderr())?;
    let outcome = if res.interrupted {
        RunOutcome::Interrupted
    } else {
        RunOutcome::Uncached
    };
    Ok(CachedRunReport {
        exit_code: res.exit_code,
        outcome,
        forced: false,
        duration: res.duration,
        saved: Duration::ZERO,
    })
}

fn replay_hit(
    entry: &CacheEntry,
    verbose_context: Option<&str>,
) -> Result<CachedRunReport, CacheError> {
    let mut stderr = io::stderr();
    let stderr_needs_newline =
        entry
            .output
            .replay(io::stdout(), &mut stderr)
            .map_err(|source| CacheError::Io {
                context: "failed to replay cached output",
                source,
            })?;
    let footer = format_cache_header(&entry.meta, unix_now_secs(), verbose_context);
    if stderr_needs_newline {
        let _ = writeln!(stderr);
    }
    let _ = writeln!(stderr, "{footer}");
    let _ = stderr.flush();

    Ok(CachedRunReport {
        exit_code: entry.meta.exit_code,
        outcome: RunOutcome::Hit,
        forced: false,
        duration: Duration::ZERO,
        saved: Duration::from_millis(entry.meta.duration_ms),
    })
}
