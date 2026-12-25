use std::env;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::cache::{
    DISABLE_ENV_VAR, FRESH_ENV_VAR, RunSnapshot, compute_run_snapshot, env_flag_enabled,
};
use crate::config::{CONFIG_FILE_NAME, LOCAL_CONFIG_DISPLAY_LABEL};
use crate::git::{GitRepo, sanitize_terminal_text};
use crate::history::describe_miss_reason;
use crate::runner::ACTIVE_ENV_VAR;
use crate::store::{CacheStore, EntryMeta, LoadOutcome, sha256_hex, unix_now_secs};

pub(crate) const MAX_DIRTY_PATHS_DISPLAYED: usize = 5;
const MAX_VERBOSE_ENV_DISPLAYED: usize = 32;
const MAX_PLAIN_ENV_VALUE_CHARS: usize = 32;

/// Built-in non-secret test environment variables whose values can be printed
/// directly in `--verbose` diagnostics (all other set env vars print a short
/// value hash so raw values are never printed to stderr).
const PLAIN_VERBOSE_ENV_VARS: &[&str] = &[
    "CGO_ENABLED",
    "CI",
    "GOARCH",
    "GOOS",
    "INSTA_UPDATE",
    "MIX_ENV",
    "MIX_TARGET",
    "MIX_TEST_PARTITION",
    "NODE_ENV",
    "PYTHONOPTIMIZE",
    "RACK_ENV",
    "RAILS_ENV",
    "RUST_BACKTRACE",
    "UPDATE_EXPECT",
    "UPDATE_SNAPSHOTS",
];

/// Dry-run inspection for `dejatest explain [--scope ...] -- <cmd>`.
///
/// Computes the cache key and checks cache status without executing `<cmd>`,
/// writing any cache files, acquiring locks, or updating LRU timestamps.
#[must_use = "propagate the process exit code"]
pub fn explain_command_to_exit_code(
    command: &[OsString],
    cwd: &Path,
    raw_scopes: &[OsString],
) -> ExitCode {
    if env_flag_enabled(DISABLE_ENV_VAR) {
        return write_stdout_line(&format!(
            "Status:     uncached (disabled via {DISABLE_ENV_VAR})\n"
        ));
    }
    if env::var_os(ACTIVE_ENV_VAR).is_some() {
        return write_stdout_line("Status:     uncached (nested dejatest run)\n");
    }
    let repo = match GitRepo::discover(cwd) {
        Ok(r) => r,
        Err(err) => {
            return write_stdout_line(&format!("Status:     uncached ({err})\n"));
        }
    };
    let snapshot = match compute_run_snapshot(&repo, command, cwd, raw_scopes, true) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(io::stderr(), "dejatest: {}", sanitize_terminal_text(&err));
            return ExitCode::from(1);
        }
    };
    let store = CacheStore::for_common_dir(&repo.common_dir);
    let fresh = env_flag_enabled(FRESH_ENV_VAR);
    let rendered = render_explain_report(&repo, &store, command, &snapshot, fresh);
    write_stdout_line(&rendered)
}

fn write_stdout_line(text: &str) -> ExitCode {
    let mut stdout = io::stdout();
    if let Err(err) = stdout.write_all(text.as_bytes())
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        let _ = writeln!(io::stderr(), "dejatest: failed to write output: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn render_explain_report(
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    snapshot: &RunSnapshot,
    fresh: bool,
) -> String {
    let mut out = String::new();
    let status_line = if fresh {
        "MISS (forced fresh run)".to_string()
    } else {
        match store.peek_with_status(&snapshot.key, snapshot.config.max_age) {
            LoadOutcome::Hit(entry) => {
                let age = format_age(unix_now_secs().saturating_sub(entry.meta.created_unix_secs));
                let dur = format_duration(Duration::from_millis(entry.meta.duration_ms));
                format!("HIT (cached {age}, {dur})")
            }
            LoadOutcome::Expired { age_ms, limit } => {
                let reason = describe_miss_reason(
                    repo,
                    store,
                    command,
                    snapshot,
                    false,
                    Some((age_ms, limit)),
                );
                format!("MISS ({reason})")
            }
            LoadOutcome::Miss => {
                let reason = describe_miss_reason(repo, store, command, snapshot, false, None);
                format!("MISS ({reason})")
            }
        }
    };

    let _ = writeln!(out, "Status:     {status_line}");
    let _ = writeln!(out, "Tree:       {}", snapshot.tree.short());
    let _ = writeln!(out, "Key:        {}", &snapshot.key.as_str()[..12]);
    if let Some(prog) = command.first() {
        let prog_clean = sanitize_terminal_text(&prog.to_string_lossy());
        let suffix = match command.len().saturating_sub(1) {
            0 => String::new(),
            1 => " (+1 arg)".to_string(),
            n => format!(" (+{n} args)"),
        };
        let _ = writeln!(out, "Command:    {prog_clean}{suffix}");
    }
    if let Some(prog) = &snapshot.resolved_program {
        let _ = writeln!(
            out,
            "Executable: {}",
            sanitize_terminal_text(&prog.canonical.to_string_lossy())
        );
    }
    let cwd_trimmed = repo.rel_cwd.to_string_lossy();
    let cwd_trimmed = cwd_trimmed.trim_end_matches('/');
    if !cwd_trimmed.is_empty() {
        let _ = writeln!(out, "Cwd:        {}", sanitize_terminal_text(cwd_trimmed));
    }
    if !snapshot.scopes.is_empty() {
        let shown: Vec<String> = snapshot
            .scopes
            .iter()
            .map(|p| sanitize_terminal_text(&p.to_string_lossy()))
            .collect();
        let _ = writeln!(out, "Scope:      {}", shown.join(", "));
    }
    let env_summary = format_verbose_env_segment(&snapshot.env_snapshot, &snapshot.config.env);
    let _ = writeln!(
        out,
        "Env:        {}",
        env_summary.trim_start_matches("env ")
    );
    if let Some(max_age) = snapshot.config.max_age {
        let _ = writeln!(out, "Max age:    {}", format_duration(max_age));
    }
    let mut cfg_files = Vec::new();
    if snapshot.config_digests.repo.is_some() {
        cfg_files.push(CONFIG_FILE_NAME);
    }
    if snapshot.config_digests.local.is_some() {
        cfg_files.push(LOCAL_CONFIG_DISPLAY_LABEL);
    }
    if !cfg_files.is_empty() {
        let _ = writeln!(out, "Config:     {}", cfg_files.join(", "));
    }
    if !snapshot.missing_files.is_empty() {
        let warning = format_path_list_warning("missing files", &snapshot.missing_files);
        let _ = writeln!(out, "Warnings:   {warning}");
    }
    out
}

#[must_use]
pub fn format_cache_header(
    meta: &EntryMeta,
    now_unix_secs: u64,
    verbose_context: Option<&str>,
) -> String {
    let short_tree: String = meta.tree_hash.chars().take(7).collect();
    let age = format_age(now_unix_secs.saturating_sub(meta.created_unix_secs));
    let dur = format_duration(Duration::from_millis(meta.duration_ms));
    match verbose_context {
        Some(ctx) => format!("dejatest: cached (tree {short_tree}, {age}, {dur}, exit 0; {ctx})"),
        None => format!("dejatest: cached (tree {short_tree}, {age}, {dur}, exit 0)"),
    }
}

/// Format active cache key context for `--verbose` diagnostics so setup
/// mismatches (such as `MIX_ENV` unset vs `test`, different `cwd`, or active
/// `--scope` paths) are immediately visible without leaking secret env values.
#[must_use]
pub fn format_key_context(
    rel_cwd: &Path,
    scopes: &[PathBuf],
    env: &[(OsString, Option<OsString>)],
    configured_env: &[String],
    missing_files: &[PathBuf],
) -> String {
    let mut parts: Vec<String> = Vec::new();

    let cwd_str = rel_cwd.to_string_lossy();
    let trimmed_cwd = cwd_str.trim_end_matches('/');
    if !trimmed_cwd.is_empty() {
        parts.push(format!("cwd {}", sanitize_terminal_text(trimmed_cwd)));
    }

    if !scopes.is_empty() {
        let shown: Vec<String> = scopes
            .iter()
            .take(MAX_DIRTY_PATHS_DISPLAYED)
            .map(|p| sanitize_terminal_text(&p.to_string_lossy()))
            .collect();
        let mut scope_text = format!("scope {}", shown.join(","));
        if scopes.len() > MAX_DIRTY_PATHS_DISPLAYED {
            let _ = write!(
                scope_text,
                " (+{} more)",
                scopes.len() - MAX_DIRTY_PATHS_DISPLAYED
            );
        }
        parts.push(scope_text);
    }

    parts.push(format_verbose_env_segment(env, configured_env));

    if !missing_files.is_empty() {
        parts.push(format_path_list_warning("missing files", missing_files));
    }

    parts.join(", ")
}

fn format_verbose_env_segment(
    env: &[(OsString, Option<OsString>)],
    configured_env: &[String],
) -> String {
    // Show built-in plain env vars (like MIX_ENV, NODE_ENV, CI) ahead of custom
    // vars so large wildcard matches never crowd out the primary test env vars.
    let mut ordered_env: Vec<(&OsString, &OsString)> = env
        .iter()
        .filter_map(|(name, val)| val.as_ref().map(|v| (name, v)))
        .collect();
    ordered_env.sort_by_key(|(name, _)| {
        let is_plain = name
            .to_str()
            .is_some_and(|n| PLAIN_VERBOSE_ENV_VARS.contains(&n));
        (!is_plain, name.as_encoded_bytes())
    });

    let mut set_env: Vec<String> = Vec::new();
    let mut extra_env = 0usize;
    for (name, val) in ordered_env {
        if set_env.len() < MAX_VERBOSE_ENV_DISPLAYED {
            let name_clean = sanitize_terminal_text(&name.to_string_lossy());
            let formatted_val = format_verbose_env_value(name, val);
            set_env.push(format!("{name_clean}={formatted_val}"));
        } else {
            extra_env += 1;
        }
    }
    if set_env.is_empty() {
        let pat_count = configured_env
            .iter()
            .filter(|s| !s.starts_with('!') && s.contains('*'))
            .count();
        let exact_count = configured_env
            .iter()
            .filter(|s| !s.starts_with('!') && !s.contains('*'))
            .count();
        match (exact_count, pat_count) {
            (0, 0) => "env none".to_string(),
            (e, 0) => format!("env none ({e} configured, 0 set)"),
            (0, 1) => "env none (1 pattern, 0 matches)".to_string(),
            (0, p) => format!("env none ({p} patterns, 0 matches)"),
            (e, 1) => format!("env none ({e} configured, 1 pattern, 0 matches)"),
            (e, p) => format!("env none ({e} configured, {p} patterns, 0 matches)"),
        }
    } else {
        let mut env_text = format!("env {}", set_env.join(" "));
        if extra_env > 0 {
            let _ = write!(env_text, " (+{extra_env} more)");
        }
        env_text
    }
}

fn format_path_list_warning(prefix: &str, items: &[PathBuf]) -> String {
    let shown: Vec<String> = items
        .iter()
        .take(MAX_DIRTY_PATHS_DISPLAYED)
        .map(|p| sanitize_terminal_text(&p.to_string_lossy()))
        .collect();
    let mut text = format!("{prefix}: {}", shown.join(", "));
    if items.len() > MAX_DIRTY_PATHS_DISPLAYED {
        let _ = write!(text, " (+{} more)", items.len() - MAX_DIRTY_PATHS_DISPLAYED);
    }
    text
}

fn format_verbose_env_value(name: &OsString, val: &OsString) -> String {
    let plain_allowed = name
        .to_str()
        .is_some_and(|n| PLAIN_VERBOSE_ENV_VARS.contains(&n));
    if plain_allowed
        && let Some(s) = val.to_str()
        && s.chars().count() <= MAX_PLAIN_ENV_VALUE_CHARS
        && !s.chars().any(char::is_control)
        && !s.chars().any(char::is_whitespace)
    {
        return sanitize_terminal_text(s);
    }
    let hex = sha256_hex(val.as_encoded_bytes());
    format!("<{}>", &hex[..6])
}

#[must_use]
pub fn format_duration(dur: Duration) -> String {
    let ms = dur.as_millis();
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let secs = dur.as_secs();
    if secs < 10 {
        let tenths = (ms % 1_000) / 100;
        return format!("{secs}.{tenths}s");
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    let rem_secs = secs % 60;
    if mins < 60 {
        return format!("{mins}m{rem_secs:02}s");
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    format!("{hours}h{rem_mins:02}m")
}

fn format_age(age_secs: u64) -> String {
    if age_secs < 5 {
        "just now".to_string()
    } else if age_secs < 60 {
        format!("{age_secs}s ago")
    } else if age_secs < 3_600 {
        format!("{}m ago", age_secs / 60)
    } else if age_secs < 86_400 {
        format!("{}h ago", age_secs / 3_600)
    } else {
        format!("{}d ago", age_secs / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::TreeHash;
    use crate::runner::{OutputLog, StreamKind};
    use crate::store::CacheEntry;

    #[test]
    fn cache_header_and_key_context_formatting() {
        let tree = TreeHash::parse("3fa2c91abcdef0123456789abcdef01234567890").unwrap();
        let mut output = OutputLog::with_max_bytes(1024);
        output.push(StreamKind::Stdout, b"ok\n");
        let mut entry = CacheEntry::from_run(&tree, 0, Duration::from_millis(41_200), output);
        entry.meta.created_unix_secs = 1_000;

        assert_eq!(
            format_cache_header(&entry.meta, 1_240, None),
            "dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0)"
        );
        assert_eq!(
            format_cache_header(&entry.meta, 1_240, Some("env MIX_ENV=test")),
            "dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0; env MIX_ENV=test)"
        );

        let ctx = format_key_context(
            Path::new("apps/web/"),
            &[PathBuf::from("backend")],
            &[
                (OsString::from("MIX_ENV"), Some(OsString::from("test"))),
                (
                    OsString::from("DB_URL"),
                    Some(OsString::from("postgres://secret")),
                ),
                (OsString::from("CI"), None),
            ],
            &["DB_URL".to_string()],
            &[PathBuf::from(".env.missing")],
        );
        assert!(
            ctx.contains("cwd apps/web") && ctx.contains("scope backend"),
            "{ctx}"
        );
        assert!(
            ctx.contains("MIX_ENV=test") && ctx.contains("DB_URL=<"),
            "{ctx}"
        );
        assert!(
            !ctx.contains("secret"),
            "custom env value must be hashed: {ctx}"
        );
        assert!(
            ctx.contains("missing files: .env.missing"),
            "warnings must appear in verbose key context: {ctx}"
        );
        assert_eq!(
            format_key_context(Path::new(""), &[], &[], &[], &[]),
            "env none"
        );
        assert_eq!(
            format_key_context(
                Path::new(""),
                &[],
                &[],
                &[
                    "APP_*".to_string(),
                    "DB_*".to_string(),
                    "!APP_LOCK".to_string(),
                ],
                &[],
            ),
            "env none (2 patterns, 0 matches)"
        );
        assert_eq!(
            format_key_context(
                Path::new(""),
                &[],
                &[],
                &["DB_URL".to_string(), "APP_*".to_string()],
                &[],
            ),
            "env none (1 configured, 1 pattern, 0 matches)"
        );
    }
}
