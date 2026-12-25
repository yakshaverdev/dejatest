use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::config::IgnoreRule;
use crate::git::TreeHash;

const KEY_VERSION: &[u8] = b"dejatest-key-v7";
const REMOTE_KEY_VERSION: &[u8] = b"dejatest-remote-v1";

pub(crate) const INTERNAL_CONTROL_ENV_VARS: &[&str] = &[
    "DEJATEST_ACTIVE",
    "DEJATEST_DISABLE",
    "DEJATEST_FRESH",
    "DEJATEST_VERBOSE",
    "DEJATEST_REMOTE_URL",
    "DEJATEST_REMOTE_MODE",
    "DEJATEST_REMOTE_TAG",
    "DEJATEST_REMOTE_SIGNING_KEY",
    "DEJATEST_S3_ENDPOINT",
    "DEJATEST_S3_REGION",
    "DEJATEST_S3_ACCESS_KEY_ID",
    "DEJATEST_S3_SECRET_ACCESS_KEY",
    "DEJATEST_S3_SESSION_TOKEN",
];

/// Internal control and secret environment variables stripped from every child
/// test process spawned by `dejatest`.
pub(crate) const CHILD_STRIPPED_ENV_VARS: &[&str] = &[
    "DEJATEST_VERBOSE",
    "DEJATEST_S3_ACCESS_KEY_ID",
    "DEJATEST_S3_SECRET_ACCESS_KEY",
    "DEJATEST_S3_SESSION_TOKEN",
    "DEJATEST_REMOTE_SIGNING_KEY",
];

pub(crate) fn is_internal_control_env(raw: &[u8]) -> bool {
    INTERNAL_CONTROL_ENV_VARS
        .iter()
        .any(|&v| v.as_bytes() == raw)
        || raw.starts_with(b"DEJATEST_S3_")
        || raw.starts_with(b"DEJATEST_REMOTE_")
}

/// Environment variables that commonly alter test execution or output.
pub const DEFAULT_ENV_VARS: &[&str] = &[
    "CGO_ENABLED",
    "CI",
    "ELIXIR_ERL_OPTIONS",
    "ERL_FLAGS",
    "GOARCH",
    "GOFLAGS",
    "GOOS",
    "INSTA_UPDATE",
    "MIX_ENV",
    "MIX_TARGET",
    "MIX_TEST_PARTITION",
    "NODE_ENV",
    "NODE_OPTIONS",
    "PYTEST_ADDOPTS",
    "PYTHONOPTIMIZE",
    "PYTHONPATH",
    "RACK_ENV",
    "RAILS_ENV",
    "RUBYOPT",
    "RUST_BACKTRACE",
    "RUSTFLAGS",
    "UPDATE_EXPECT",
    "UPDATE_SNAPSHOTS",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey(String);

impl CacheKey {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Content-addressed portable cache key shared across machines with the same
/// OS, architecture, optional remote tag, and repository inputs.
///
/// Distinct from [`CacheKey`] so local keys (which include host-specific binary
/// paths and `mtime`) can never be mixed with remote object keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemoteCacheKey(String);

impl RemoteCacheKey {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RemoteCacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone)]
pub struct RemoteCacheKeyInput<'a> {
    pub platform_os: &'a str,
    pub platform_arch: &'a str,
    pub remote_tag: Option<&'a str>,
    pub tree_hash: &'a TreeHash,
    pub rel_cwd: &'a Path,
    pub command: &'a [OsString],
    pub resolved_program: Option<&'a ProgramIdentity>,
    pub env: Vec<(OsString, Option<OsString>)>,
    pub env_patterns: &'a [String],
    pub scopes: &'a [PathBuf],
    pub external_scope_symlinks: &'a [(PathBuf, PathBuf)],
    pub ignores: &'a [IgnoreRule],
    pub extra_files_hash: Option<&'a str>,
    pub program_content_hash: Option<&'a str>,
}

impl RemoteCacheKey {
    /// Compute a portable remote cache key, or return `None` if the run relies
    /// on host-specific `external_scope_symlinks` that cannot be safely shared
    /// across machines.
    #[must_use]
    pub fn compute(mut input: RemoteCacheKeyInput<'_>) -> Option<Self> {
        if !input.external_scope_symlinks.is_empty() {
            return None;
        }
        input
            .env
            .sort_by(|a, b| a.0.as_encoded_bytes().cmp(b.0.as_encoded_bytes()));

        let mut hasher = Sha256::new();
        update_bytes(&mut hasher, REMOTE_KEY_VERSION);
        update_bytes(&mut hasher, input.platform_os.as_bytes());
        update_bytes(&mut hasher, input.platform_arch.as_bytes());
        match input.remote_tag {
            Some(tag) => {
                hasher.update([1u8]);
                update_bytes(&mut hasher, tag.as_bytes());
            }
            None => hasher.update([0u8]),
        }
        update_bytes(&mut hasher, input.tree_hash.as_str().as_bytes());
        update_bytes(&mut hasher, input.rel_cwd.as_os_str().as_encoded_bytes());

        update_len(&mut hasher, input.command.len());
        for arg in input.command {
            update_bytes(&mut hasher, arg.as_encoded_bytes());
        }

        // Portable program identity: preserve repo-relative invocation paths
        // (including in-repo virtualenvs like `.venv/bin/python` whose canonical
        // target is `/usr/bin/python3`) while stripping host-specific prefixes
        // and external binary `mtime`.
        match input.resolved_program {
            Some(prog) if prog.canonical.is_relative() => {
                hasher.update([1u8]); // In-repo executable
                if prog.invocation.is_relative() {
                    hasher.update([1u8]);
                    update_bytes(&mut hasher, prog.invocation.as_os_str().as_encoded_bytes());
                } else {
                    hasher.update([0u8]);
                }
                update_bytes(&mut hasher, prog.canonical.as_os_str().as_encoded_bytes());
            }
            Some(prog) => {
                hasher.update([2u8]); // External executable
                if prog.invocation.is_relative() {
                    hasher.update([1u8]);
                    update_bytes(&mut hasher, prog.invocation.as_os_str().as_encoded_bytes());
                } else {
                    hasher.update([0u8]);
                }
                if let Some(name) = prog.canonical.file_name() {
                    hasher.update([1u8]);
                    update_bytes(&mut hasher, name.as_encoded_bytes());
                } else {
                    hasher.update([0u8]);
                }
            }
            None => hasher.update([0u8]),
        }

        update_len(&mut hasher, input.env.len());
        for (name, value) in &input.env {
            update_bytes(&mut hasher, name.as_encoded_bytes());
            match value {
                Some(v) => {
                    hasher.update([1u8]);
                    update_bytes(&mut hasher, v.as_encoded_bytes());
                }
                None => hasher.update([0u8]),
            }
        }

        update_len(&mut hasher, input.env_patterns.len());
        for pattern in input.env_patterns {
            update_bytes(&mut hasher, pattern.as_bytes());
        }

        update_len(&mut hasher, input.scopes.len());
        for scope in input.scopes {
            update_bytes(&mut hasher, scope.as_os_str().as_encoded_bytes());
        }

        update_len(&mut hasher, input.ignores.len());
        for ig in input.ignores {
            hasher.update([u8::from(ig.negated)]);
            update_bytes(&mut hasher, ig.pattern.as_bytes());
        }

        match input.extra_files_hash {
            Some(digest) => {
                hasher.update([1u8]);
                update_bytes(&mut hasher, digest.as_bytes());
            }
            None => hasher.update([0u8]),
        }

        match input.program_content_hash {
            Some(digest) => {
                hasher.update([1u8]);
                update_bytes(&mut hasher, digest.as_bytes());
            }
            None => hasher.update([0u8]),
        }

        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        Some(Self(hex))
    }
}

/// Lightweight O(1) filesystem stat identity for local executable change
/// detection (size, mtime, plus inode and ctime on Unix so `touch -r` or
/// same-size replacements still invalidate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStatIdentity {
    pub len: u64,
    pub mtime_nanos: i128,
    pub ctime_nanos: i128,
    pub ino: u64,
}

/// Identifies a resolved executable without erasing symlink identity.
///
/// `invocation` preserves the symlink's own directory/name (needed for Python
/// virtualenvs and mise shims), while `canonical` captures the resolved target
/// so symlinked version upgrades (e.g. Homebrew) still invalidate the key.
/// For executables outside the git worktree (and large gitignored in-repo
/// executables), `external_stat` records [`FileStatIdentity`] so in-place
/// binary updates (`apt upgrade`, `brew upgrade`, `touch -r` replacements)
/// invalidate cached runs without breaking cross-worktree sharing for tracked
/// or small gitignored scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramIdentity {
    pub invocation: PathBuf,
    pub canonical: PathBuf,
    pub external_stat: Option<FileStatIdentity>,
}

#[derive(Debug, Clone)]
pub struct CacheKeyInput<'a> {
    pub tree_hash: &'a TreeHash,
    pub rel_cwd: &'a Path,
    pub command: &'a [OsString],
    pub resolved_program: Option<&'a ProgramIdentity>,
    pub env: Vec<(OsString, Option<OsString>)>,
    pub env_patterns: &'a [String],
    pub scopes: &'a [PathBuf],
    pub external_scope_symlinks: &'a [(PathBuf, PathBuf)],
    pub ignores: &'a [IgnoreRule],
    pub extra_files_hash: Option<&'a str>,
    pub program_content_hash: Option<&'a str>,
    pub remote_tag: Option<&'a str>,
}

impl CacheKey {
    #[must_use]
    pub fn compute(mut input: CacheKeyInput<'_>) -> Self {
        input
            .env
            .sort_by(|a, b| a.0.as_encoded_bytes().cmp(b.0.as_encoded_bytes()));

        let mut hasher = Sha256::new();
        update_bytes(&mut hasher, KEY_VERSION);
        update_bytes(&mut hasher, input.tree_hash.as_str().as_bytes());
        update_bytes(&mut hasher, input.rel_cwd.as_os_str().as_encoded_bytes());

        update_len(&mut hasher, input.command.len());
        for arg in input.command {
            update_bytes(&mut hasher, arg.as_encoded_bytes());
        }

        match input.resolved_program {
            Some(prog) => {
                hasher.update([1u8]);
                update_bytes(&mut hasher, prog.invocation.as_os_str().as_encoded_bytes());
                update_bytes(&mut hasher, prog.canonical.as_os_str().as_encoded_bytes());
                match prog.external_stat {
                    Some(stat) => {
                        hasher.update([1u8]);
                        hasher.update(stat.len.to_le_bytes());
                        hasher.update(stat.mtime_nanos.to_le_bytes());
                        hasher.update(stat.ctime_nanos.to_le_bytes());
                        hasher.update(stat.ino.to_le_bytes());
                    }
                    None => hasher.update([0u8]),
                }
            }
            None => hasher.update([0u8]),
        }

        update_len(&mut hasher, input.env.len());
        for (name, value) in &input.env {
            update_bytes(&mut hasher, name.as_encoded_bytes());
            match value {
                Some(v) => {
                    hasher.update([1u8]);
                    update_bytes(&mut hasher, v.as_encoded_bytes());
                }
                None => hasher.update([0u8]),
            }
        }

        update_len(&mut hasher, input.env_patterns.len());
        for pattern in input.env_patterns {
            update_bytes(&mut hasher, pattern.as_bytes());
        }

        update_len(&mut hasher, input.scopes.len());
        for scope in input.scopes {
            update_bytes(&mut hasher, scope.as_os_str().as_encoded_bytes());
        }

        update_len(&mut hasher, input.external_scope_symlinks.len());
        for (link, target) in input.external_scope_symlinks {
            update_bytes(&mut hasher, link.as_os_str().as_encoded_bytes());
            update_bytes(&mut hasher, target.as_os_str().as_encoded_bytes());
        }

        update_len(&mut hasher, input.ignores.len());
        for ig in input.ignores {
            hasher.update([u8::from(ig.negated)]);
            update_bytes(&mut hasher, ig.pattern.as_bytes());
        }

        match input.extra_files_hash {
            Some(digest) => {
                hasher.update([1u8]);
                update_bytes(&mut hasher, digest.as_bytes());
            }
            None => hasher.update([0u8]),
        }

        match input.program_content_hash {
            Some(digest) => {
                hasher.update([1u8]);
                update_bytes(&mut hasher, digest.as_bytes());
            }
            None => hasher.update([0u8]),
        }

        match input.remote_tag {
            Some(tag) => {
                hasher.update([1u8]);
                update_bytes(&mut hasher, tag.as_bytes());
            }
            None => hasher.update([0u8]),
        }

        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }
}

/// Snapshot the default relevant environment variables from the current process.
#[must_use]
pub fn collect_default_env() -> Vec<(OsString, Option<OsString>)> {
    collect_env(&[])
}

/// Snapshot [`DEFAULT_ENV_VARS`] plus `extra_specs` (exact names, `*` globs,
/// and `!` exclusions), then force-include any exact variable names in
/// `force_include` (so an explicit exact `env = ["VAR"]` on a matching rule is
/// never silently cancelled by a top-level `!VAR` or `!GLOB*` exclusion).
#[must_use]
pub fn collect_env_with_overrides(
    extra_specs: &[String],
    force_include: &[String],
) -> Vec<(OsString, Option<OsString>)> {
    if force_include.is_empty() {
        return collect_env(extra_specs);
    }
    let mut map: BTreeMap<OsString, Option<OsString>> =
        collect_env(extra_specs).into_iter().collect();
    for name in force_include {
        let key = OsString::from(name);
        map.entry(key).or_insert_with(|| env::var_os(name));
    }
    map.into_iter().collect()
}

/// Snapshot [`DEFAULT_ENV_VARS`] plus `extra_specs` (exact names, `*` globs,
/// and `!` exclusions).
///
/// Exact names are always recorded (preserving unset vs empty). Glob patterns
/// match against currently set process variables, excluding internal
/// `DEJATEST_*` control variables. Leading `!` entries exclude matching names
/// from both globs and built-in defaults.
#[must_use]
pub fn collect_env(extra_specs: &[String]) -> Vec<(OsString, Option<OsString>)> {
    let has_pos_globs = extra_specs
        .iter()
        .any(|s| !s.starts_with('!') && s.contains('*'));
    if !has_pos_globs {
        let mut neg_exact: Vec<&[u8]> = Vec::new();
        let mut neg_globs: Vec<&[u8]> = Vec::new();
        for spec in extra_specs {
            if let Some(rest) = spec.strip_prefix('!') {
                if rest.contains('*') {
                    neg_globs.push(rest.as_bytes());
                } else {
                    neg_exact.push(rest.as_bytes());
                }
            }
        }
        let is_excluded = |raw: &[u8]| {
            neg_exact.contains(&raw) || neg_globs.iter().any(|pat| wildcard_match(pat, raw))
        };
        let mut out: BTreeMap<OsString, Option<OsString>> = BTreeMap::new();
        for &name in DEFAULT_ENV_VARS {
            if !is_excluded(name.as_bytes()) {
                out.insert(OsString::from(name), env::var_os(name));
            }
        }
        for name in extra_specs {
            if name.starts_with('!') || is_excluded(name.as_bytes()) {
                continue;
            }
            out.entry(OsString::from(name))
                .or_insert_with(|| env::var_os(name));
        }
        return out.into_iter().collect();
    }

    let snapshot: Vec<(OsString, OsString)> = env::vars_os().collect();
    collect_env_from(extra_specs, &snapshot)
}

#[must_use]
pub fn collect_env_from(
    extra_specs: &[String],
    process_env: &[(OsString, OsString)],
) -> Vec<(OsString, Option<OsString>)> {
    let mut env_lookup: BTreeMap<&OsStr, &OsStr> = BTreeMap::new();
    for (k, v) in process_env {
        env_lookup.insert(k.as_os_str(), v.as_os_str());
    }

    let mut pos_exact: Vec<&str> = Vec::new();
    let mut pos_globs: Vec<&[u8]> = Vec::new();
    let mut neg_exact: Vec<&[u8]> = Vec::new();
    let mut neg_globs: Vec<&[u8]> = Vec::new();
    for spec in extra_specs {
        if let Some(rest) = spec.strip_prefix('!') {
            if rest.contains('*') {
                neg_globs.push(rest.as_bytes());
            } else {
                neg_exact.push(rest.as_bytes());
            }
        } else if spec.contains('*') {
            pos_globs.push(spec.as_bytes());
        } else {
            pos_exact.push(spec.as_str());
        }
    }

    let is_excluded = |raw: &[u8]| {
        neg_exact.contains(&raw) || neg_globs.iter().any(|pat| wildcard_match(pat, raw))
    };

    let mut out: BTreeMap<OsString, Option<OsString>> = BTreeMap::new();
    for &name in DEFAULT_ENV_VARS {
        if is_excluded(name.as_bytes()) {
            continue;
        }
        let key = OsStr::new(name);
        out.insert(
            key.to_os_string(),
            env_lookup.get(key).map(|v| (*v).to_os_string()),
        );
    }

    for spec in pos_exact {
        if is_excluded(spec.as_bytes()) {
            continue;
        }
        let key = OsStr::new(spec);
        out.entry(key.to_os_string())
            .or_insert_with(|| env_lookup.get(key).map(|v| (*v).to_os_string()));
    }

    if !pos_globs.is_empty() {
        for (name, val) in process_env {
            let raw = name.as_encoded_bytes();
            if is_internal_control_env(raw) || is_excluded(raw) {
                continue;
            }
            if pos_globs.iter().any(|pat| wildcard_match(pat, raw)) {
                out.insert(name.clone(), Some(val.clone()));
            }
        }
    }

    out.into_iter().collect()
}

/// Iterative O(pattern * text) `*` glob matcher over raw bytes (no exponential backtracking).
pub(crate) fn wildcard_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star_idx = Some(p);
            match_idx = t;
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some(star) = star_idx {
            p = star + 1;
            match_idx += 1;
            t = match_idx;
        } else {
            return false;
        }
    }

    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// Resolve `program` to a [`ProgramIdentity`] for cache keying.
///
/// Paths inside `work_tree` are stripped to relative paths so identical
/// checkouts across different worktrees still share a cache key.
#[must_use]
pub fn resolve_program_for_key(
    program: &OsStr,
    cwd: &Path,
    work_tree: &Path,
) -> Option<ProgramIdentity> {
    resolve_program_with_path(program, cwd, work_tree, env::var_os("PATH").as_deref())
}

#[must_use]
pub fn resolve_program_with_path(
    program: &OsStr,
    cwd: &Path,
    work_tree: &Path,
    path_env: Option<&OsStr>,
) -> Option<ProgramIdentity> {
    let raw = resolve_executable(program, cwd, path_env)?;
    let canonical_wt = std::fs::canonicalize(work_tree).unwrap_or_else(|_| work_tree.to_path_buf());
    let invocation = normalize_against_worktree(canonicalize_parent(&raw), &canonical_wt);
    let canonical_abs = std::fs::canonicalize(&raw).unwrap_or_else(|_| raw.clone());
    let canonical = normalize_against_worktree(canonical_abs.clone(), &canonical_wt);
    let external_stat = if canonical.is_absolute() {
        stat_file_identity(&canonical_abs)
    } else {
        None
    };
    Some(ProgramIdentity {
        invocation,
        canonical,
        external_stat,
    })
}

pub(crate) fn stat_file_identity(path: &Path) -> Option<FileStatIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_nanos = system_time_nanos(meta.modified().ok()?);
    #[cfg(unix)]
    let (ctime_nanos, ino) = {
        use std::os::unix::fs::MetadataExt;
        let ctime_nanos = i128::from(meta.ctime())
            .saturating_mul(1_000_000_000)
            .saturating_add(i128::from(meta.ctime_nsec()));
        (ctime_nanos, meta.ino())
    };
    #[cfg(not(unix))]
    let (ctime_nanos, ino) = (0i128, 0u64);
    Some(FileStatIdentity {
        len: meta.len(),
        mtime_nanos,
        ctime_nanos,
        ino,
    })
}

fn system_time_nanos(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
        Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
    }
}

fn canonicalize_parent(path: &Path) -> PathBuf {
    let Some(file_name) = path.file_name() else {
        return path.to_path_buf();
    };
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    match parent.and_then(|p| std::fs::canonicalize(p).ok()) {
        Some(canon_parent) => canon_parent.join(file_name),
        None => path.to_path_buf(),
    }
}

fn normalize_against_worktree(path: PathBuf, canonical_wt: &Path) -> PathBuf {
    match path.strip_prefix(canonical_wt) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => path,
    }
}

fn resolve_executable(program: &OsStr, cwd: &Path, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let prog_path = Path::new(program);
    if prog_path.components().count() > 1 {
        let candidate = cwd.join(prog_path);
        return is_executable_file(&candidate).then_some(candidate);
    }

    let path_env = path_env?;
    for dir in env::split_paths(path_env) {
        let candidate = cwd.join(dir).join(prog_path);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn update_len(hasher: &mut Sha256, len: usize) {
    let len_u64 = u64::try_from(len).expect("length fits in u64");
    hasher.update(len_u64.to_le_bytes());
}

fn update_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    update_len(hasher, bytes.len());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn tree(ch: char) -> TreeHash {
        TreeHash::parse(std::iter::repeat_n(ch, 40).collect::<String>()).unwrap()
    }

    fn os_vec(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn env_pairs(pairs: &[(&str, Option<&str>)]) -> Vec<(OsString, Option<OsString>)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), v.map(OsString::from)))
            .collect()
    }

    fn make_key(
        tree_hash: &TreeHash,
        rel_cwd: &str,
        command: &[OsString],
        resolved_program: Option<&ProgramIdentity>,
        env: Vec<(OsString, Option<OsString>)>,
    ) -> CacheKey {
        CacheKey::compute(CacheKeyInput {
            tree_hash,
            rel_cwd: Path::new(rel_cwd),
            command,
            resolved_program,
            env,
            env_patterns: &[],
            scopes: &[],
            external_scope_symlinks: &[],
            ignores: &[],
            extra_files_hash: None,
            program_content_hash: None,
            remote_tag: None,
        })
    }

    fn stat(len: u64, mtime_nanos: i128) -> FileStatIdentity {
        FileStatIdentity {
            len,
            mtime_nanos,
            ctime_nanos: mtime_nanos,
            ino: 42,
        }
    }

    #[test]
    fn cache_key_determinism_and_sensitivity() {
        let t_a = tree('a');
        let t_b = tree('b');
        let cmd = os_vec(&["mix", "test"]);
        let env = env_pairs(&[("MIX_ENV", Some("test")), ("CI", None)]);
        let prog = ProgramIdentity {
            invocation: PathBuf::from("/usr/bin/mix"),
            canonical: PathBuf::from("/usr/bin/mix"),
            external_stat: Some(stat(1024, 1_700_000_000_000_000_000)),
        };

        let base = make_key(&t_a, "", &cmd, Some(&prog), env.clone());
        assert_eq!(base.as_str().len(), 64);

        let reordered = make_key(
            &t_a,
            "",
            &cmd,
            Some(&prog),
            env_pairs(&[("CI", None), ("MIX_ENV", Some("test"))]),
        );
        assert_eq!(base, reordered, "env ordering must not affect key");

        let other_venv = ProgramIdentity {
            invocation: PathBuf::from("/venv2/bin/mix"),
            canonical: PathBuf::from("/usr/bin/mix"),
            external_stat: prog.external_stat,
        };
        let upgraded = ProgramIdentity {
            invocation: PathBuf::from("/usr/bin/mix"),
            canonical: PathBuf::from("/opt/elixir-1.18/bin/mix"),
            external_stat: prog.external_stat,
        };
        let in_place_size_upgrade = ProgramIdentity {
            invocation: PathBuf::from("/usr/bin/mix"),
            canonical: PathBuf::from("/usr/bin/mix"),
            external_stat: Some(stat(2048, 1_700_000_000_000_000_000)),
        };
        let in_place_mtime_upgrade = ProgramIdentity {
            invocation: PathBuf::from("/usr/bin/mix"),
            canonical: PathBuf::from("/usr/bin/mix"),
            external_stat: Some(stat(1024, 1_700_000_000_000_000_001)),
        };
        let empty_ci = env_pairs(&[("MIX_ENV", Some("test")), ("CI", Some(""))]);

        let variants = [
            ("tree", make_key(&t_b, "", &cmd, Some(&prog), env.clone())),
            (
                "cwd",
                make_key(&t_a, "apps/web/", &cmd, Some(&prog), env.clone()),
            ),
            (
                "symlink path",
                make_key(&t_a, "", &cmd, Some(&other_venv), env.clone()),
            ),
            (
                "canonical target",
                make_key(&t_a, "", &cmd, Some(&upgraded), env.clone()),
            ),
            (
                "external binary size",
                make_key(&t_a, "", &cmd, Some(&in_place_size_upgrade), env.clone()),
            ),
            (
                "external binary mtime ns",
                make_key(&t_a, "", &cmd, Some(&in_place_mtime_upgrade), env.clone()),
            ),
            (
                "unset vs empty env",
                make_key(&t_a, "", &cmd, Some(&prog), empty_ci),
            ),
        ];
        for (label, variant) in variants {
            assert_ne!(base, variant, "case must invalidate key: {label}");
        }
        assert_config_key_variants(&base, &t_a, &cmd, &prog, &env);

        // Duplicate built-in var in extra_vars must not change collect_env output.
        assert_eq!(collect_env(&["CI".to_string()]), collect_default_env());

        assert_ne!(
            make_key(&t_a, "", &os_vec(&["a", "b c"]), None, vec![]),
            make_key(&t_a, "", &os_vec(&["a b", "c"]), None, vec![]),
            "arg boundaries must not collide"
        );

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;

            let first = make_key(
                &t_a,
                "",
                &[OsString::from("p"), OsString::from_vec(vec![0xff])],
                None,
                vec![],
            );
            let second = make_key(
                &t_a,
                "",
                &[OsString::from("p"), OsString::from_vec(vec![0xfe])],
                None,
                vec![],
            );
            assert_ne!(first, second, "distinct non-UTF-8 args must not collide");
        }
    }

    fn assert_config_key_variants(
        base: &CacheKey,
        tree_hash: &TreeHash,
        command: &[OsString],
        prog: &ProgramIdentity,
        env: &[(OsString, Option<OsString>)],
    ) {
        let env_patterns = ["DATASETS_*".to_string()];
        let scopes = [PathBuf::from("backend")];
        let ext_symlinks = [(PathBuf::from("/tmp/alias"), PathBuf::from("/tmp/base"))];
        let ignores = [IgnoreRule::exclude("docs/**")];
        let mk = || CacheKeyInput {
            tree_hash,
            rel_cwd: Path::new(""),
            command,
            resolved_program: Some(prog),
            env: env.to_vec(),
            env_patterns: &[],
            scopes: &[],
            external_scope_symlinks: &[],
            ignores: &[],
            extra_files_hash: None,
            program_content_hash: None,
            remote_tag: None,
        };
        let cases = [
            (
                "remote tag",
                CacheKeyInput {
                    remote_tag: Some("rust-1.89"),
                    ..mk()
                },
            ),
            (
                "env patterns",
                CacheKeyInput {
                    env_patterns: &env_patterns,
                    ..mk()
                },
            ),
            (
                "scopes",
                CacheKeyInput {
                    scopes: &scopes,
                    ..mk()
                },
            ),
            (
                "external scope symlinks",
                CacheKeyInput {
                    external_scope_symlinks: &ext_symlinks,
                    ..mk()
                },
            ),
            (
                "ignores",
                CacheKeyInput {
                    ignores: &ignores,
                    ..mk()
                },
            ),
            (
                "extra files hash",
                CacheKeyInput {
                    extra_files_hash: Some("deadbeef"),
                    ..mk()
                },
            ),
            (
                "program content hash",
                CacheKeyInput {
                    program_content_hash: Some("cafebabe"),
                    ..mk()
                },
            ),
        ];
        for (label, input) in cases {
            assert_ne!(
                *base,
                CacheKey::compute(input),
                "case must invalidate key: {label}"
            );
        }

        // Wildcard env collection matches prefix/suffix/middle globs, respects `!` exclusions,
        // and skips DEJATEST_* controls.
        let fake_env = vec![
            (OsString::from("CI"), OsString::from("true")),
            (OsString::from("DATASETS_DIR"), OsString::from("/data")),
            (OsString::from("DATASETS_LOCK"), OsString::from("1")),
            (OsString::from("DATASETS_*X"), OsString::from("star")),
            (OsString::from("REDIS_URL"), OsString::from("redis://1")),
            (OsString::from("APP_PROD_KEY"), OsString::from("k1")),
            (OsString::from("APP_TMP_KEY"), OsString::from("skip")),
            (OsString::from("UNRELATED"), OsString::from("x")),
            (OsString::from("DEJATEST_VERBOSE"), OsString::from("1")),
            (
                OsString::from("DEJATEST_S3_SECRET_ACCESS_KEY"),
                OsString::from("top-secret"),
            ),
            (
                OsString::from("DEJATEST_REMOTE_SIGNING_KEY"),
                OsString::from("sig-secret"),
            ),
        ];
        let specs = vec![
            "DATASETS_*".to_string(),
            "!DATASETS_LOCK".to_string(),
            "*_URL".to_string(),
            "APP_*_KEY".to_string(),
            "*_KEY".to_string(),
            "!APP_TMP_*".to_string(),
            "!CI".to_string(),
            "*_VERBOSE".to_string(),
            "EXACT_MISSING".to_string(),
        ];
        let collected = collect_env_from(&specs, &fake_env);
        let lookup = |k: &str| {
            collected
                .iter()
                .find(|(name, _)| name == k)
                .map(|(_, val)| val.clone())
        };
        assert_eq!(lookup("DATASETS_DIR"), Some(Some(OsString::from("/data"))));
        assert_eq!(lookup("DATASETS_LOCK"), None);
        assert_eq!(lookup("DEJATEST_S3_SECRET_ACCESS_KEY"), None);
        assert_eq!(lookup("DEJATEST_REMOTE_SIGNING_KEY"), None);
        assert_eq!(lookup("DATASETS_*X"), Some(Some(OsString::from("star"))));
        assert_eq!(lookup("REDIS_URL"), Some(Some(OsString::from("redis://1"))));
        assert_eq!(lookup("APP_PROD_KEY"), Some(Some(OsString::from("k1"))));
        assert_eq!(lookup("APP_TMP_KEY"), None);
        assert_eq!(lookup("CI"), None);
        assert_eq!(lookup("EXACT_MISSING"), Some(None));
        assert_eq!(lookup("UNRELATED"), None);
        assert_eq!(lookup("DEJATEST_VERBOSE"), None);

        assert_remote_key_portability_and_isolation(tree_hash, command, env);
    }

    fn assert_remote_key_portability_and_isolation(
        tree_hash: &TreeHash,
        command: &[OsString],
        env: &[(OsString, Option<OsString>)],
    ) {
        let host_a = ProgramIdentity {
            invocation: PathBuf::from("/Users/alice/.cargo/bin/mix"),
            canonical: PathBuf::from("/opt/homebrew/bin/mix"),
            external_stat: Some(FileStatIdentity {
                len: 1000,
                mtime_nanos: 1_700_000_000,
                ctime_nanos: 1_700_000_000,
                ino: 1,
            }),
        };
        let host_b = ProgramIdentity {
            invocation: PathBuf::from("/home/runner/.asdf/shims/mix"),
            canonical: PathBuf::from("/usr/local/bin/mix"),
            external_stat: Some(FileStatIdentity {
                len: 2048,
                mtime_nanos: 1_900_000_000,
                ctime_nanos: 1_900_000_000,
                ino: 2,
            }),
        };
        let mk_base = || RemoteCacheKeyInput {
            platform_os: "linux",
            platform_arch: "x86_64",
            remote_tag: None,
            tree_hash,
            rel_cwd: Path::new(""),
            command,
            resolved_program: Some(&host_a),
            env: env.to_vec(),
            env_patterns: &[],
            scopes: &[],
            external_scope_symlinks: &[],
            ignores: &[],
            extra_files_hash: None,
            program_content_hash: None,
        };

        // Different host install paths / mtimes on same OS+arch share a remote key.
        let k_a = RemoteCacheKey::compute(mk_base()).unwrap();
        let k_b = RemoteCacheKey::compute(RemoteCacheKeyInput {
            resolved_program: Some(&host_b),
            ..mk_base()
        })
        .unwrap();
        assert_eq!(k_a, k_b);

        // Non-empty external scope symlinks opt out of remote caching (`None`).
        let ext_links = [(PathBuf::from("/tmp/alias"), PathBuf::from("/tmp/base"))];
        assert_eq!(
            RemoteCacheKey::compute(RemoteCacheKeyInput {
                external_scope_symlinks: &ext_links,
                ..mk_base()
            }),
            None
        );

        // In-repo virtualenvs (`.venv-a` vs `.venv-b` vs system) must NOT collide.
        let venv_a = ProgramIdentity {
            invocation: PathBuf::from(".venv-a/bin/python"),
            canonical: PathBuf::from("/usr/bin/python3.12"),
            external_stat: None,
        };
        let venv_b = ProgramIdentity {
            invocation: PathBuf::from(".venv-b/bin/python"),
            canonical: PathBuf::from("/usr/bin/python3.12"),
            external_stat: None,
        };
        let sys_py = ProgramIdentity {
            invocation: PathBuf::from("/usr/bin/python"),
            canonical: PathBuf::from("/usr/bin/python3.12"),
            external_stat: None,
        };
        let key_venv_one = RemoteCacheKey::compute(RemoteCacheKeyInput {
            resolved_program: Some(&venv_a),
            ..mk_base()
        })
        .unwrap();
        let key_venv_two = RemoteCacheKey::compute(RemoteCacheKeyInput {
            resolved_program: Some(&venv_b),
            ..mk_base()
        })
        .unwrap();
        let key_system_py = RemoteCacheKey::compute(RemoteCacheKeyInput {
            resolved_program: Some(&sys_py),
            ..mk_base()
        })
        .unwrap();
        assert_ne!(key_venv_one, key_venv_two);
        assert_ne!(key_venv_one, key_system_py);

        // Every remaining field in `RemoteCacheKeyInput` invalidates the remote key.
        let other_tree = tree('f');
        let other_cmd = os_vec(&["mix", "test", "--trace"]);
        let env_patterns = ["APP_*".to_string()];
        let scopes = [PathBuf::from("backend")];
        let ignores = [IgnoreRule::exclude("docs/**")];
        let in_repo = ProgramIdentity {
            invocation: PathBuf::from("mix"),
            canonical: PathBuf::from("mix"),
            external_stat: None,
        };
        let busybox = ProgramIdentity {
            invocation: PathBuf::from("/bin/sh"),
            canonical: PathBuf::from("/bin/busybox"),
            external_stat: None,
        };
        let dash = ProgramIdentity {
            invocation: PathBuf::from("/bin/sh"),
            canonical: PathBuf::from("/usr/bin/dash"),
            external_stat: None,
        };
        assert_ne!(
            RemoteCacheKey::compute(RemoteCacheKeyInput {
                resolved_program: Some(&busybox),
                ..mk_base()
            })
            .unwrap(),
            RemoteCacheKey::compute(RemoteCacheKeyInput {
                resolved_program: Some(&dash),
                ..mk_base()
            })
            .unwrap()
        );
        for (label, input) in [
            (
                "os",
                RemoteCacheKeyInput {
                    platform_os: "macos",
                    ..mk_base()
                },
            ),
            (
                "arch",
                RemoteCacheKeyInput {
                    platform_arch: "aarch64",
                    ..mk_base()
                },
            ),
            (
                "tag",
                RemoteCacheKeyInput {
                    remote_tag: Some("ubuntu-24.04"),
                    ..mk_base()
                },
            ),
            (
                "tree",
                RemoteCacheKeyInput {
                    tree_hash: &other_tree,
                    ..mk_base()
                },
            ),
            (
                "cwd",
                RemoteCacheKeyInput {
                    rel_cwd: Path::new("sub/"),
                    ..mk_base()
                },
            ),
            (
                "command",
                RemoteCacheKeyInput {
                    command: &other_cmd,
                    ..mk_base()
                },
            ),
            (
                "in-repo vs external",
                RemoteCacheKeyInput {
                    resolved_program: Some(&in_repo),
                    ..mk_base()
                },
            ),
            (
                "env",
                RemoteCacheKeyInput {
                    env: env_pairs(&[("MIX_ENV", Some("dev"))]),
                    ..mk_base()
                },
            ),
            (
                "env_patterns",
                RemoteCacheKeyInput {
                    env_patterns: &env_patterns,
                    ..mk_base()
                },
            ),
            (
                "scopes",
                RemoteCacheKeyInput {
                    scopes: &scopes,
                    ..mk_base()
                },
            ),
            (
                "ignores",
                RemoteCacheKeyInput {
                    ignores: &ignores,
                    ..mk_base()
                },
            ),
            (
                "extra_files_hash",
                RemoteCacheKeyInput {
                    extra_files_hash: Some("deadbeef"),
                    ..mk_base()
                },
            ),
            (
                "program_content_hash",
                RemoteCacheKeyInput {
                    program_content_hash: Some("cafebabe"),
                    ..mk_base()
                },
            ),
        ] {
            assert_ne!(
                k_a,
                RemoteCacheKey::compute(input).unwrap(),
                "remote key must vary with: {label}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn program_resolution_preserves_symlinks_and_relative_paths() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("dejatest-key-test-{}-{seq}", std::process::id()));
        let wt = root.join("wt");
        let bin_dir = wt.join("bin");
        let v1_bin = root.join("v1/bin");
        let v2_bin = root.join("v2/bin");
        let real_bin = root.join("real/python3");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&v1_bin).unwrap();
        fs::create_dir_all(&v2_bin).unwrap();
        fs::create_dir_all(real_bin.parent().unwrap()).unwrap();

        let make_exec = |p: &Path| {
            fs::write(p, "#!/bin/sh\n").unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };

        let wt_script = bin_dir.join("run");
        make_exec(&wt_script);
        make_exec(&real_bin);
        symlink(&real_bin, v1_bin.join("python")).unwrap();
        symlink(&real_bin, v2_bin.join("python")).unwrap();

        // In-worktree relative PATH entry resolves against `cwd`, strips worktree prefix,
        // and leaves `external_stat` as None so worktrees with different mtimes share keys.
        let wt_id = resolve_program_with_path(OsStr::new("run"), &wt, &wt, Some(OsStr::new("bin")))
            .unwrap();
        assert_eq!(wt_id.invocation, Path::new("bin/run"));
        assert_eq!(wt_id.canonical, Path::new("bin/run"));
        assert_eq!(wt_id.external_stat, None);

        // Two virtualenvs symlinking the same binary keep distinct identities,
        // while both record `external_stat` for the external target.
        let id1 =
            resolve_program_with_path(OsStr::new("python"), &wt, &wt, Some(v1_bin.as_os_str()))
                .unwrap();
        let id2 =
            resolve_program_with_path(OsStr::new("python"), &wt, &wt, Some(v2_bin.as_os_str()))
                .unwrap();
        assert_ne!(
            id1.invocation, id2.invocation,
            "venv symlink paths must differ"
        );
        assert_eq!(
            id1.canonical, id2.canonical,
            "canonical target matches shared binary"
        );
        assert!(id1.external_stat.is_some());
        assert_eq!(id1.external_stat, id2.external_stat);
        assert_ne!(
            id1, id2,
            "full ProgramIdentity must distinguish virtualenvs"
        );

        // In-place replacement of the external binary changes `external_stat`.
        fs::write(&real_bin, "#!/bin/sh\necho upgraded\n").unwrap();
        let id1_upgraded =
            resolve_program_with_path(OsStr::new("python"), &wt, &wt, Some(v1_bin.as_os_str()))
                .unwrap();
        assert_ne!(id1_upgraded.external_stat, id1.external_stat);

        // Missing program returns None.
        assert_eq!(
            resolve_program_with_path(
                OsStr::new("definitely-missing"),
                &wt,
                &wt,
                Some(OsStr::new(""))
            ),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }
}
