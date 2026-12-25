use std::env;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::config::{
    CONFIG_FILE_NAME, ConfigDigests, EffectiveConfig, LOCAL_CONFIG_DISPLAY_LABEL,
    MAX_PROGRAM_FILE_BYTES, RepoConfig, hash_extra_files, hash_in_repo_program, resolve_scopes,
};
use crate::explain::{
    MAX_DIRTY_PATHS_DISPLAYED, format_cache_header_with_source, format_duration, format_key_context,
};
use crate::git::{GitRepo, TreeHash, sanitize_terminal_text};
use crate::history::{
    LastPassWrite, build_last_pass_record, compute_last_pass_id, describe_miss_reason,
    generate_record_salt,
};
use crate::key::{
    CacheKey, CacheKeyInput, ProgramIdentity, RemoteCacheKey, RemoteCacheKeyInput,
    collect_env_with_overrides, resolve_program_for_key, stat_file_identity,
};
use crate::remote::{
    RemoteCredentials, RemoteMode, RemoteResolution, ResolvedRemoteConfig, resolve_remote_from_env,
};
use crate::runner::{
    ACTIVE_ENV_VAR, DEFAULT_MAX_CAPTURE_BYTES, OutputLog, run_command, run_command_with_sinks,
};
use crate::s3::{self, RemoteFetchOutcome};
use crate::stats::{EventLog, RunEvent};
use crate::store::{CacheEntry, CacheError, CacheStore, LoadOutcome, unix_now_secs};

const MAX_KEY_RECOMPUTE_ATTEMPTS: usize = 4;
const SMALL_IGNORED_PROGRAM_HASH_MAX_BYTES: u64 = 1024 * 1024;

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
    pub(crate) program_is_ignored: bool,
    pub(crate) remote_tag: Option<String>,
    pub(crate) key_context: String,
    pub(crate) key: CacheKey,
    pub(crate) remote: RemoteResolution,
    pub(crate) remote_key: Option<RemoteCacheKey>,
    pub(crate) remote_skip_reason: Option<String>,
}

pub(crate) fn remote_invalidated_id(key: &RemoteCacheKey) -> String {
    format!("r-{}", key.as_str())
}

struct PendingRemoteUpload {
    config: ResolvedRemoteConfig,
    credentials: RemoteCredentials,
    remote_key: RemoteCacheKey,
    entry: CacheEntry,
}

enum RemoteFetchStep {
    Hit(Box<CacheEntry>),
    InputsChanged(Result<SnapshotPrep, String>),
    Continue { transport_failed: bool },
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
        from_remote: bool,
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
        remote_transport_failed: bool,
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
    let compute_state =
        || prepare_run_snapshot(&repo, command, cwd, &options.scopes, verbose, false);

    let (lock, snapshot, expired, remote_transport_failed) =
        match prepare_locked_run(&repo, &store, command, fresh, verbose, &compute_state) {
            LockStep::Hit {
                entry,
                key_context,
                from_remote,
            } => {
                let ctx = verbose.then_some(key_context.as_str());
                return replay_and_log(
                    &event_log,
                    &repo.rel_cwd,
                    command,
                    &entry,
                    ctx,
                    from_remote,
                );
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
                remote_transport_failed,
            } => (lock, snapshot, expired, remote_transport_failed),
        };

    execute_locked_miss(
        &repo,
        &store,
        &event_log,
        command,
        cwd,
        options,
        fresh,
        verbose,
        lock,
        &snapshot,
        expired,
        remote_transport_failed,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_locked_miss(
    repo: &GitRepo,
    store: &CacheStore,
    event_log: &EventLog,
    command: &[OsString],
    cwd: &Path,
    options: &RunOptions,
    fresh: bool,
    verbose: bool,
    mut lock: File,
    snapshot: &RunSnapshot,
    expired: Option<(u64, Duration)>,
    remote_transport_failed: bool,
) -> Result<CachedRunReport, CacheError> {
    if verbose {
        let reason = describe_miss_reason(repo, store, command, snapshot, fresh, expired);
        let _ = writeln!(io::stderr(), "dejatest: miss ({reason})");
    }

    let res = run_command(command, cwd)?;
    let need_post_remote_key = snapshot.remote_key.is_some();
    let compute_post_state = || {
        prepare_run_snapshot(
            repo,
            command,
            cwd,
            &options.scopes,
            false,
            need_post_remote_key,
        )
    };
    let (outcome, pending_upload) = finalize_run_storage(
        repo,
        store,
        command,
        snapshot,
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
    // Release the stripe lock before any network upload so waiting local processes
    // immediately serve the newly stored local entry without waiting on S3/R2 I/O.
    drop(lock);

    if matches!(outcome, RunOutcome::MissStored | RunOutcome::FreshStored) {
        let uploaded_remote =
            complete_remote_upload(pending_upload, remote_transport_failed, verbose);
        if verbose {
            let dur = format_duration(res.duration);
            let remote_suffix = if uploaded_remote {
                ", uploaded to remote"
            } else {
                ""
            };
            let _ = writeln!(
                io::stderr(),
                "dejatest: stored (tree {}, {dur}, exit 0{remote_suffix}; {})",
                snapshot.tree.short(),
                snapshot.key_context
            );
        }
    }

    let report = CachedRunReport {
        exit_code: res.exit_code,
        outcome,
        forced: fresh,
        duration: res.duration,
        saved: Duration::ZERO,
    };
    record_event(event_log, &repo.rel_cwd, command, &report);
    Ok(report)
}

pub(crate) fn prepare_run_snapshot(
    repo: &GitRepo,
    command: &[OsString],
    cwd: &Path,
    raw_scopes: &[OsString],
    verbose: bool,
    include_remote_key: bool,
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
    let mut resolved_program: Option<ProgramIdentity> = command
        .first()
        .and_then(|prog| resolve_program_for_key(prog, cwd, &repo.work_tree));
    let filtered = !scopes.is_empty() || effective.ignore.iter().any(|r| !r.negated);
    let (program_content_hash, program_is_ignored) =
        fingerprint_in_repo_program(repo, resolved_program.as_mut(), filtered)?;
    let remote = resolve_remote_from_env(&loaded.config.remote);
    let remote_tag = if effective.is_remote_disabled() {
        None
    } else {
        remote_config_from_resolution(&remote).and_then(|c| c.tag.clone())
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
        remote_tag: remote_tag.as_deref(),
    });
    let mut snapshot = RunSnapshot {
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
        program_is_ignored,
        remote_tag,
        key_context,
        key,
        remote,
        remote_key: None,
        remote_skip_reason: None,
    };
    if include_remote_key {
        ensure_remote_key(repo, command, &mut snapshot);
    }
    Ok(SnapshotPrep::Ready(Box::new(snapshot)))
}

fn fingerprint_in_repo_program(
    repo: &GitRepo,
    resolved_program: Option<&mut ProgramIdentity>,
    filtered: bool,
) -> Result<(Option<String>, bool), String> {
    let Some(prog) = resolved_program else {
        return Ok((None, false));
    };
    if !prog.canonical.is_relative() {
        return Ok((None, false));
    }
    if filtered {
        let hash =
            hash_in_repo_program(&repo.work_tree, &prog.canonical).map_err(|e| e.to_string())?;
        return Ok((hash, false));
    }
    if !repo.is_path_ignored(&prog.canonical) {
        return Ok((None, false));
    }
    // Gitignored in-repo executables (e.g. `./target/debug/tool`, `node_modules/.bin/eslint`)
    // are absent from `tree_hash`. Hash small executables (<= 1 MiB) by content alone so
    // identical tools still share cache entries across worktrees and `touch`. Fall back to
    // O(1) stat identity (size, mtime, ctime, inode) for large or unreadable (`0111`) files.
    let full_path = repo.work_tree.join(&prog.canonical);
    let stat = stat_file_identity(&full_path);
    let content_hash = if stat.is_some_and(|s| s.len <= SMALL_IGNORED_PROGRAM_HASH_MAX_BYTES) {
        hash_in_repo_program(&repo.work_tree, &prog.canonical).unwrap_or(None)
    } else {
        None
    };
    if content_hash.is_none() {
        prog.external_stat = stat;
    }
    Ok((content_hash, true))
}

fn ensure_remote_key(repo: &GitRepo, command: &[OsString], snapshot: &mut RunSnapshot) {
    if snapshot.remote_key.is_some() || snapshot.remote_skip_reason.is_some() {
        return;
    }
    if snapshot.effective.is_remote_disabled() {
        return;
    }
    let Some(remote_cfg) = remote_config_from_resolution(&snapshot.remote) else {
        return;
    };

    // Reuse `program_content_hash` when already computed; otherwise only hash an
    // in-repo executable when it is gitignored (tracked/untracked non-ignored
    // executables on unfiltered runs are already covered by `tree_hash`).
    let remote_program_hash: Option<String> = if snapshot.program_content_hash.is_some() {
        snapshot.program_content_hash.clone()
    } else if snapshot.program_is_ignored
        && let Some(rel) = snapshot
            .resolved_program
            .as_ref()
            .filter(|p| p.canonical.is_relative())
            .map(|p| p.canonical.as_path())
    {
        match hash_in_repo_program(&repo.work_tree, rel) {
            Ok(h) => h,
            Err(err) => {
                snapshot.remote_skip_reason = Some(err.to_string());
                return;
            }
        }
    } else {
        None
    };

    let env_patterns = snapshot.effective.env_patterns();
    match RemoteCacheKey::compute(RemoteCacheKeyInput {
        platform_os: env::consts::OS,
        platform_arch: env::consts::ARCH,
        remote_tag: remote_cfg.tag.as_deref(),
        tree_hash: &snapshot.tree,
        rel_cwd: &repo.rel_cwd,
        command,
        resolved_program: snapshot.resolved_program.as_ref(),
        env: snapshot.env_snapshot.clone(),
        env_patterns: &env_patterns,
        scopes: &snapshot.scopes,
        external_scope_symlinks: &snapshot.external_scope_symlinks,
        ignores: &snapshot.effective.ignore,
        extra_files_hash: snapshot.extra_files_hash.as_deref(),
        program_content_hash: remote_program_hash.as_deref(),
    }) {
        Some(key) => snapshot.remote_key = Some(key),
        None => snapshot.remote_skip_reason = Some("external scope symlinks".to_string()),
    }
}

fn remote_config_from_resolution(res: &RemoteResolution) -> Option<&ResolvedRemoteConfig> {
    match res {
        RemoteResolution::Ready { config, .. }
        | RemoteResolution::MissingCredentials(config)
        | RemoteResolution::IncompleteCredentials { config, .. } => Some(config),
        RemoteResolution::NotConfigured | RemoteResolution::InvalidEnv(_) => None,
    }
}

fn log_remote_skip_notice(snapshot: &RunSnapshot) {
    if snapshot.effective.is_remote_disabled() {
        return;
    }
    match &snapshot.remote {
        RemoteResolution::InvalidEnv(msg) => {
            let _ = writeln!(
                io::stderr(),
                "dejatest: remote skipped ({})",
                sanitize_terminal_text(msg)
            );
        }
        RemoteResolution::IncompleteCredentials { detail, .. } => {
            let _ = writeln!(io::stderr(), "dejatest: remote skipped ({detail})");
        }
        RemoteResolution::Ready { .. } if snapshot.remote_key.is_none() => {
            if let Some(reason) = &snapshot.remote_skip_reason {
                let _ = writeln!(
                    io::stderr(),
                    "dejatest: remote skipped ({})",
                    sanitize_terminal_text(reason)
                );
            }
        }
        RemoteResolution::NotConfigured
        | RemoteResolution::MissingCredentials(_)
        | RemoteResolution::Ready { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn try_fetch_remote_and_verify(
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    snapshot: &RunSnapshot,
    fresh: bool,
    verbose: bool,
    expired: &mut Option<(u64, Duration)>,
    compute_state: &impl Fn() -> Result<SnapshotPrep, String>,
) -> RemoteFetchStep {
    if fresh || snapshot.effective.is_remote_disabled() {
        return RemoteFetchStep::Continue {
            transport_failed: false,
        };
    }
    let RemoteResolution::Ready {
        config,
        credentials,
    } = &snapshot.remote
    else {
        return RemoteFetchStep::Continue {
            transport_failed: false,
        };
    };
    let Some(remote_key) = snapshot.remote_key.as_ref() else {
        return RemoteFetchStep::Continue {
            transport_failed: false,
        };
    };
    if store.is_invalidated(snapshot.key.as_str())
        || store.is_invalidated(&remote_invalidated_id(remote_key))
    {
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: remote fetch skipped (invalidated by previous local run)"
            );
        }
        return RemoteFetchStep::Continue {
            transport_failed: false,
        };
    }

    match s3::fetch_entry(
        config,
        credentials,
        remote_key,
        &snapshot.tree,
        snapshot.effective.max_age,
    ) {
        RemoteFetchOutcome::Hit(entry) => {
            // Re-verify inputs did not mutate while the remote GET was in flight.
            let mut after_res = compute_state();
            if let Ok(SnapshotPrep::Ready(ref mut after)) = after_res {
                ensure_remote_key(repo, command, after);
            }
            let unchanged = matches!(
                &after_res,
                Ok(SnapshotPrep::Ready(after))
                    if after.key == snapshot.key
                        && after.config_digests == snapshot.config_digests
                        && after.remote_key == snapshot.remote_key
                        && after.remote == snapshot.remote
            );
            if unchanged {
                RemoteFetchStep::Hit(entry)
            } else {
                RemoteFetchStep::InputsChanged(after_res)
            }
        }
        RemoteFetchOutcome::Expired { age_ms, limit } => {
            if expired.is_none() {
                *expired = Some((age_ms, limit));
            }
            RemoteFetchStep::Continue {
                transport_failed: false,
            }
        }
        RemoteFetchOutcome::Miss => RemoteFetchStep::Continue {
            transport_failed: false,
        },
        RemoteFetchOutcome::Error(msg) => {
            if verbose {
                let _ = writeln!(
                    io::stderr(),
                    "dejatest: remote fetch skipped ({})",
                    sanitize_terminal_text(&msg)
                );
            }
            RemoteFetchStep::Continue {
                transport_failed: false,
            }
        }
        RemoteFetchOutcome::TransportError(msg) => {
            if verbose {
                let _ = writeln!(
                    io::stderr(),
                    "dejatest: remote fetch skipped ({})",
                    sanitize_terminal_text(&msg)
                );
            }
            RemoteFetchStep::Continue {
                transport_failed: true,
            }
        }
    }
}

fn write_through_remote_entry(
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    snapshot: &RunSnapshot,
    entry: &CacheEntry,
    verbose: bool,
) -> bool {
    let Some(remote_key) = snapshot.remote_key.as_ref() else {
        return false;
    };
    let remote_inv_id = remote_invalidated_id(remote_key);
    let last_id = compute_last_pass_id(&repo.rel_cwd, command);
    let salt = generate_record_salt();
    let last_record = build_last_pass_record(snapshot, &salt);
    match store.store_remote_write_through(
        &snapshot.key,
        &remote_inv_id,
        entry,
        LastPassWrite {
            id: &last_id,
            record: &last_record,
            env_snapshot: &snapshot.env_snapshot,
        },
    ) {
        Ok(true) => true,
        Ok(false) => {
            if verbose {
                let _ = writeln!(
                    io::stderr(),
                    "dejatest: remote fetch skipped (invalidated by previous local run)"
                );
            }
            false
        }
        Err(err) => {
            if verbose {
                let _ = writeln!(
                    io::stderr(),
                    "dejatest: warning: failed to store remote entry locally: {err}"
                );
            }
            !store.is_invalidated(snapshot.key.as_str())
                && !store.is_invalidated(&remote_inv_id)
                && !store.is_entry_blocked_by_cutoff(&entry.meta)
        }
    }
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
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    fresh: bool,
    verbose: bool,
    compute_state: &impl Fn() -> Result<SnapshotPrep, String>,
) -> LockStep {
    let mut snapshot = match unwrap_snapshot_prep(compute_state()) {
        Ok(s) => s,
        Err(step) => return step,
    };

    for attempt in 0..MAX_KEY_RECOMPUTE_ATTEMPTS {
        // Fast path: serve existing entry without touching the lock or remote cache.
        if !fresh
            && let LoadOutcome::Hit(entry) =
                store.load_with_status(&snapshot.key, snapshot.effective.max_age)
        {
            return LockStep::Hit {
                entry: Box::new(entry),
                key_context: snapshot.key_context,
                from_remote: false,
            };
        }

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
            match refresh_waited_snapshot(&snapshot, attempt, compute_state) {
                WaitRefresh::Same(s) => snapshot = s,
                WaitRefresh::Retry(next) => {
                    drop(lock);
                    snapshot = next;
                    continue;
                }
                WaitRefresh::Stop(step) => {
                    drop(lock);
                    return step;
                }
            }
        }

        let expired = match check_local_under_lock(store, &snapshot, fresh) {
            LocalLockCheck::Hit(entry) => {
                drop(lock);
                return LockStep::Hit {
                    entry,
                    key_context: snapshot.key_context,
                    from_remote: false,
                };
            }
            LocalLockCheck::Expired(exp) => Some(exp),
            LocalLockCheck::Miss => None,
        };

        if waited && !fresh && lock_marked_uncacheable(&mut lock, &snapshot.key) {
            drop(lock);
            return uncacheable_waiter_step(&snapshot.key_context);
        }

        match resolve_locked_remote(
            repo,
            store,
            command,
            lock,
            snapshot,
            fresh,
            verbose,
            expired,
            attempt,
            compute_state,
        ) {
            RemoteLockAction::Done(step) => return step,
            RemoteLockAction::Retry(next) => snapshot = next,
        }
    }

    LockStep::Uncached {
        reason: Some("inputs kept changing while waiting for cache lock".into()),
        verbose_only: true,
    }
}

enum RemoteLockAction {
    Done(LockStep),
    Retry(Box<RunSnapshot>),
}

#[allow(clippy::too_many_arguments)]
fn resolve_locked_remote(
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    mut lock: File,
    mut snapshot: Box<RunSnapshot>,
    fresh: bool,
    verbose: bool,
    mut expired: Option<(u64, Duration)>,
    attempt: usize,
    compute_state: &impl Fn() -> Result<SnapshotPrep, String>,
) -> RemoteLockAction {
    // Lazily compute the remote key only on a local miss when remote is ready.
    if matches!(snapshot.remote, RemoteResolution::Ready { .. }) {
        ensure_remote_key(repo, command, &mut snapshot);
    }
    if verbose {
        log_remote_skip_notice(&snapshot);
    }

    match try_fetch_remote_and_verify(
        repo,
        store,
        command,
        &snapshot,
        fresh,
        verbose,
        &mut expired,
        compute_state,
    ) {
        RemoteFetchStep::Hit(entry) => {
            if write_through_remote_entry(repo, store, command, &snapshot, &entry, verbose) {
                set_lock_uncacheable_marker(&mut lock, None);
                drop(lock);
                RemoteLockAction::Done(LockStep::Hit {
                    entry,
                    key_context: snapshot.key_context,
                    from_remote: true,
                })
            } else {
                RemoteLockAction::Done(LockStep::Run {
                    lock,
                    snapshot,
                    expired,
                    remote_transport_failed: false,
                })
            }
        }
        RemoteFetchStep::InputsChanged(after_res) => {
            drop(lock);
            match unwrap_snapshot_prep(after_res) {
                Ok(_) if attempt + 1 == MAX_KEY_RECOMPUTE_ATTEMPTS => {
                    RemoteLockAction::Done(LockStep::Uncached {
                        reason: Some("inputs kept changing while fetching remote cache".into()),
                        verbose_only: true,
                    })
                }
                Ok(next) => RemoteLockAction::Retry(next),
                Err(step) => RemoteLockAction::Done(step),
            }
        }
        RemoteFetchStep::Continue { transport_failed } => RemoteLockAction::Done(LockStep::Run {
            lock,
            snapshot,
            expired,
            remote_transport_failed: transport_failed,
        }),
    }
}

enum WaitRefresh {
    Same(Box<RunSnapshot>),
    Retry(Box<RunSnapshot>),
    Stop(LockStep),
}

fn refresh_waited_snapshot(
    snapshot: &RunSnapshot,
    attempt: usize,
    compute_state: &impl Fn() -> Result<SnapshotPrep, String>,
) -> WaitRefresh {
    let next_snapshot = match unwrap_snapshot_prep(compute_state()) {
        Ok(s) => s,
        Err(step) => return WaitRefresh::Stop(step),
    };
    if next_snapshot.key != snapshot.key {
        if attempt + 1 == MAX_KEY_RECOMPUTE_ATTEMPTS {
            return WaitRefresh::Stop(LockStep::Uncached {
                reason: Some("inputs kept changing while waiting for cache lock".into()),
                verbose_only: true,
            });
        }
        return WaitRefresh::Retry(next_snapshot);
    }
    WaitRefresh::Same(next_snapshot)
}

enum LocalLockCheck {
    Hit(Box<CacheEntry>),
    Expired((u64, Duration)),
    Miss,
}

fn check_local_under_lock(
    store: &CacheStore,
    snapshot: &RunSnapshot,
    fresh: bool,
) -> LocalLockCheck {
    if fresh {
        return LocalLockCheck::Miss;
    }
    match store.load_with_status(&snapshot.key, snapshot.effective.max_age) {
        LoadOutcome::Hit(entry) => LocalLockCheck::Hit(Box::new(entry)),
        LoadOutcome::Expired { age_ms, limit } => LocalLockCheck::Expired((age_ms, limit)),
        LoadOutcome::Miss => LocalLockCheck::Miss,
    }
}

fn uncacheable_waiter_step(key_context: &str) -> LockStep {
    let reason = if key_context.is_empty() {
        "previous run for this key was not cacheable".into()
    } else {
        format!("previous run for this key was not cacheable; {key_context}")
    };
    LockStep::Uncached {
        reason: Some(reason),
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
    from_remote: bool,
) -> Result<CachedRunReport, CacheError> {
    let report = replay_hit(entry, verbose_context, from_remote)?;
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

fn invalidate_stale_entry(
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    snapshot: &RunSnapshot,
) {
    if let Err(err) = store.remove(&snapshot.key) {
        let _ = writeln!(
            io::stderr(),
            "dejatest: warning: failed to invalidate stale cache entry: {err}"
        );
    }
    let mut need_conservative_cutoff = false;
    let computed_remote_key = if snapshot.remote_key.is_some() {
        snapshot.remote_key.clone()
    } else if !snapshot.effective.is_remote_disabled()
        && remote_config_from_resolution(&snapshot.remote).is_some()
    {
        match compute_remote_key_for_invalidation(repo, command, snapshot) {
            RemoteInvalidationKey::Key(rk) => Some(rk),
            RemoteInvalidationKey::Skip => None,
            RemoteInvalidationKey::ExecutableMutated => {
                need_conservative_cutoff = true;
                None
            }
        }
    } else {
        None
    };
    let remote_id = computed_remote_key.as_ref().map(remote_invalidated_id);
    let mut ids: Vec<&str> = vec![snapshot.key.as_str()];
    if let Some(ref rid) = remote_id {
        ids.push(rid.as_str());
    }
    if let Err(err) = store.mark_invalidated_many(&ids) {
        let _ = writeln!(
            io::stderr(),
            "dejatest: warning: failed to record cache invalidation: {err}"
        );
    }
    if need_conservative_cutoff && let Err(err) = store.record_conservative_invalidation_cutoff() {
        let _ = writeln!(
            io::stderr(),
            "dejatest: warning: failed to record cache invalidation cutoff: {err}"
        );
    }
}

enum RemoteInvalidationKey {
    Key(RemoteCacheKey),
    Skip,
    ExecutableMutated,
}

fn compute_remote_key_for_invalidation(
    repo: &GitRepo,
    command: &[OsString],
    snapshot: &RunSnapshot,
) -> RemoteInvalidationKey {
    let Some(remote_cfg) = remote_config_from_resolution(&snapshot.remote) else {
        return RemoteInvalidationKey::Skip;
    };
    let remote_program_hash: Option<String> = if snapshot.program_content_hash.is_some() {
        snapshot.program_content_hash.clone()
    } else if snapshot.program_is_ignored
        && let Some(prog) = snapshot
            .resolved_program
            .as_ref()
            .filter(|p| p.canonical.is_relative())
    {
        // This large ignored executable was not hashed before execution (e.g. missing
        // credentials). If it already exceeded the remote hashing limit before the run,
        // no remote entry could have existed for it, so skip without advancing the cutoff.
        if prog
            .external_stat
            .is_some_and(|s| s.len > MAX_PROGRAM_FILE_BYTES)
        {
            return RemoteInvalidationKey::Skip;
        }
        // Only hash if its pre-run stat identity still matches both before and after
        // hashing; otherwise fall back to a conservative invalidation cutoff.
        let full_path = repo.work_tree.join(&prog.canonical);
        let before_stat = stat_file_identity(&full_path);
        if before_stat.is_none() || before_stat != prog.external_stat {
            return RemoteInvalidationKey::ExecutableMutated;
        }
        let Ok(Some(hashed)) = hash_in_repo_program(&repo.work_tree, &prog.canonical) else {
            return RemoteInvalidationKey::ExecutableMutated;
        };
        let after_stat = stat_file_identity(&full_path);
        if after_stat != prog.external_stat {
            return RemoteInvalidationKey::ExecutableMutated;
        }
        Some(hashed)
    } else {
        None
    };
    let env_patterns = snapshot.effective.env_patterns();
    match RemoteCacheKey::compute(RemoteCacheKeyInput {
        platform_os: env::consts::OS,
        platform_arch: env::consts::ARCH,
        remote_tag: remote_cfg.tag.as_deref(),
        tree_hash: &snapshot.tree,
        rel_cwd: &repo.rel_cwd,
        command,
        resolved_program: snapshot.resolved_program.as_ref(),
        env: snapshot.env_snapshot.clone(),
        env_patterns: &env_patterns,
        scopes: &snapshot.scopes,
        external_scope_symlinks: &snapshot.external_scope_symlinks,
        ignores: &snapshot.effective.ignore,
        extra_files_hash: snapshot.extra_files_hash.as_deref(),
        program_content_hash: remote_program_hash.as_deref(),
    }) {
        Some(rk) => RemoteInvalidationKey::Key(rk),
        None => RemoteInvalidationKey::Skip,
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
) -> (RunOutcome, Option<PendingRemoteUpload>) {
    if interrupted {
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached (interrupted; {})",
                snapshot.key_context
            );
        }
        return (RunOutcome::Interrupted, None);
    }
    if exit_code != 0 {
        invalidate_stale_entry(repo, store, command, snapshot);
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached (exit {exit_code}; {})",
                snapshot.key_context
            );
        }
        return (RunOutcome::Failed, None);
    }
    if output.is_truncated() {
        invalidate_stale_entry(repo, store, command, snapshot);
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached (output exceeded {} MiB; {})",
                DEFAULT_MAX_CAPTURE_BYTES / (1024 * 1024),
                snapshot.key_context
            );
        }
        return (RunOutcome::Truncated, None);
    }

    // Recompute the full snapshot (re-resolving scopes, symlinks, executable
    // identity, config, tree, extra files, and remote key when active) so any
    // mid-run mutation prevents storing a mismatched result locally or remotely.
    let after_res = compute_state();
    let unchanged_after = match &after_res {
        Ok(SnapshotPrep::Ready(after))
            if after.key == snapshot.key
                && after.config_digests == snapshot.config_digests
                && after.remote_key == snapshot.remote_key =>
        {
            Some(after.as_ref())
        }
        _ => None,
    };

    if let Some(after) = unchanged_after {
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
                if let Some(rk) = &snapshot.remote_key {
                    store.clear_invalidated(&remote_invalidated_id(rk));
                }
                let pending = prepare_remote_upload(snapshot, after, entry, verbose);
                let outcome = if fresh {
                    RunOutcome::FreshStored
                } else {
                    RunOutcome::MissStored
                };
                (outcome, pending)
            }
            Err(err) => {
                let _ = writeln!(io::stderr(), "dejatest: warning: {err}");
                invalidate_stale_entry(repo, store, command, snapshot);
                (RunOutcome::Uncached, None)
            }
        }
    } else {
        invalidate_stale_entry(repo, store, command, snapshot);
        if verbose {
            let detail = describe_dirty_inputs(repo, snapshot, &after_res);
            let _ = writeln!(
                io::stderr(),
                "dejatest: not cached ({detail}; {})",
                snapshot.key_context
            );
        }
        (RunOutcome::DirtyTree, None)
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

fn prepare_remote_upload(
    before: &RunSnapshot,
    after: &RunSnapshot,
    entry: CacheEntry,
    verbose: bool,
) -> Option<PendingRemoteUpload> {
    if before.effective.is_remote_disabled() {
        return None;
    }
    let RemoteResolution::Ready {
        config,
        credentials,
    } = &before.remote
    else {
        return None;
    };
    if config.mode != RemoteMode::ReadWrite {
        return None;
    }
    let remote_key = before.remote_key.as_ref()?;
    if after.remote_key != before.remote_key || after.remote != before.remote {
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: remote upload skipped (remote inputs changed during run)"
            );
        }
        return None;
    }
    Some(PendingRemoteUpload {
        config: config.clone(),
        credentials: credentials.clone(),
        remote_key: remote_key.clone(),
        entry,
    })
}

fn complete_remote_upload(
    pending: Option<PendingRemoteUpload>,
    remote_transport_failed: bool,
    verbose: bool,
) -> bool {
    let Some(upload) = pending else {
        return false;
    };
    if remote_transport_failed {
        if verbose {
            let _ = writeln!(
                io::stderr(),
                "dejatest: remote upload skipped (remote unreachable during fetch)"
            );
        }
        return false;
    }
    match s3::upload_entry(
        &upload.config,
        &upload.credentials,
        &upload.remote_key,
        &upload.entry,
    ) {
        Ok(()) => true,
        Err(msg) => {
            if verbose {
                let _ = writeln!(
                    io::stderr(),
                    "dejatest: remote upload skipped ({})",
                    sanitize_terminal_text(&msg)
                );
            }
            false
        }
    }
}

fn replay_hit(
    entry: &CacheEntry,
    verbose_context: Option<&str>,
    from_remote: bool,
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
    let footer =
        format_cache_header_with_source(&entry.meta, unix_now_secs(), verbose_context, from_remote);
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
