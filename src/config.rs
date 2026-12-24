use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::git::GitRepo;
use crate::key::INTERNAL_CONTROL_ENV_VARS;

/// Optional committed repository configuration file at the git worktree root.
pub const CONFIG_FILE_NAME: &str = ".dejatest.toml";

/// Optional personal per-repository configuration file inside `<git-common-dir>`,
/// shared across all worktrees without touching tracked or untracked repo files.
pub const LOCAL_CONFIG_REL_PATH: &str = "dejatest/config.toml";

/// Human-readable display label for the personal local config file.
pub const LOCAL_CONFIG_DISPLAY_LABEL: &str = "<git-common-dir>/dejatest/config.toml";

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_EXTRA_FILES_COUNT: usize = 256;
const MAX_EXTRA_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_EXTRA_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PROGRAM_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_AGE_LIMIT_SECS: u64 = 3_650 * 86_400; // 10 years

/// Normalized `ignore` entry from `.dejatest.toml` or local `config.toml`.
///
/// Storing `negated` separately from `pattern` ensures literal paths starting
/// with `!` (such as `./!docs/`) are never misinterpreted as exceptions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IgnoreRule {
    pub negated: bool,
    pub pattern: String,
}

impl IgnoreRule {
    #[must_use]
    pub fn exclude(pattern: impl Into<String>) -> Self {
        Self {
            negated: false,
            pattern: pattern.into(),
        }
    }

    #[must_use]
    pub fn include(pattern: impl Into<String>) -> Self {
        Self {
            negated: true,
            pattern: pattern.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoConfig {
    pub env: Vec<String>,
    pub files: Vec<PathBuf>,
    pub ignore: Vec<IgnoreRule>,
    pub max_age: Option<Duration>,
}

impl RepoConfig {
    /// Return only the wildcard patterns (entries containing `*`) from `env`.
    #[must_use]
    pub fn env_patterns(&self) -> Vec<String> {
        self.env
            .iter()
            .filter(|entry| entry.contains('*'))
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigDigests {
    /// SHA-256 hex digest of raw `<work_tree>/.dejatest.toml` when present.
    pub repo: Option<String>,
    /// SHA-256 hex digest of raw `<common_dir>/dejatest/config.toml` when present.
    pub local: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedConfig {
    pub config: RepoConfig,
    pub digests: ConfigDigests,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepoConfig {
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    max_age: Option<String>,
}

#[derive(Debug)]
pub enum ConfigError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    TooLarge {
        path: PathBuf,
        limit_bytes: u64,
    },
    NotARegularFile {
        path: PathBuf,
    },
    Parse {
        label: &'static str,
        detail: String,
    },
    InvalidField {
        label: &'static str,
        field: &'static str,
        value: String,
        reason: &'static str,
    },
    ScopeOutsideRepo {
        raw: String,
    },
    ScopeNotFound {
        raw: String,
    },
    InvalidScope {
        raw: String,
        reason: &'static str,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "failed to read `{}`: {source}", path.display())
            }
            Self::TooLarge { path, limit_bytes } => write!(
                f,
                "`{}` exceeds maximum size of {} bytes",
                path.display(),
                limit_bytes
            ),
            Self::NotARegularFile { path } => {
                write!(f, "`{}` is not a regular file", path.display())
            }
            Self::Parse { label, detail } => write!(f, "invalid {label}: {detail}"),
            Self::InvalidField {
                label,
                field,
                value,
                reason,
            } => write!(f, "invalid {label} `{field}` entry `{value}`: {reason}"),
            Self::ScopeOutsideRepo { raw } => {
                write!(f, "invalid --scope `{raw}`: path escapes repository root")
            }
            Self::ScopeNotFound { raw } => {
                write!(
                    f,
                    "invalid --scope `{raw}`: path does not exist in repository"
                )
            }
            Self::InvalidScope { raw, reason } => {
                write!(f, "invalid --scope `{raw}`: {reason}")
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl RepoConfig {
    /// Load and validate `<work_tree>/.dejatest.toml` if it exists.
    ///
    /// A missing file returns [`LoadedConfig::default()`].
    pub fn load(work_tree: &Path) -> Result<LoadedConfig, ConfigError> {
        let (config, repo_digest) =
            load_single_config_file(&work_tree.join(CONFIG_FILE_NAME), CONFIG_FILE_NAME)?;
        Ok(LoadedConfig {
            config,
            digests: ConfigDigests {
                repo: repo_digest,
                local: None,
            },
        })
    }

    /// Load and merge `<work_tree>/.dejatest.toml` and `<common_dir>/dejatest/config.toml`.
    ///
    /// Missing files are ignored; if both exist, each list field is merged as a
    /// sorted, deduplicated union.
    pub fn load_for_repo(work_tree: &Path, common_dir: &Path) -> Result<LoadedConfig, ConfigError> {
        let (repo_cfg, repo_digest) =
            load_single_config_file(&work_tree.join(CONFIG_FILE_NAME), CONFIG_FILE_NAME)?;
        let (local_cfg, local_digest) = load_single_config_file(
            &common_dir.join(LOCAL_CONFIG_REL_PATH),
            LOCAL_CONFIG_DISPLAY_LABEL,
        )?;
        let merged = merge_configs(repo_cfg, local_cfg)?;
        Ok(LoadedConfig {
            config: merged,
            digests: ConfigDigests {
                repo: repo_digest,
                local: local_digest,
            },
        })
    }
}

fn load_single_config_file(
    path: &Path,
    label: &'static str,
) -> Result<(RepoConfig, Option<String>), ConfigError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok((RepoConfig::default(), None));
        }
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !meta.is_file() {
        return Err(ConfigError::NotARegularFile {
            path: path.to_path_buf(),
        });
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(ConfigError::TooLarge {
            path: path.to_path_buf(),
            limit_bytes: MAX_CONFIG_BYTES,
        });
    }

    let bytes = read_bounded_file(path, MAX_CONFIG_BYTES)?;
    let raw_sha256 = Some(sha256_hex(&bytes));
    let text = String::from_utf8(bytes).map_err(|err| ConfigError::Parse {
        label,
        detail: format!("file is not valid UTF-8: {err}"),
    })?;
    let raw: RawRepoConfig = toml::from_str(&text).map_err(|err| ConfigError::Parse {
        label,
        detail: err.to_string(),
    })?;
    let config = validate_raw_config(raw, label)?;
    Ok((config, raw_sha256))
}

fn merge_configs(repo: RepoConfig, local: RepoConfig) -> Result<RepoConfig, ConfigError> {
    let env: BTreeSet<String> = repo.env.into_iter().chain(local.env).collect();
    let files: BTreeSet<PathBuf> = repo.files.into_iter().chain(local.files).collect();
    if files.len() > MAX_EXTRA_FILES_COUNT {
        return Err(ConfigError::InvalidField {
            label: LOCAL_CONFIG_DISPLAY_LABEL,
            field: "files",
            value: files.len().to_string(),
            reason: "merged config has too many entries (maximum 256)",
        });
    }
    let ignore: BTreeSet<IgnoreRule> = repo.ignore.into_iter().chain(local.ignore).collect();
    let max_age = match (repo.max_age, local.max_age) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    Ok(RepoConfig {
        env: env.into_iter().collect(),
        files: files.into_iter().collect(),
        ignore: ignore.into_iter().collect(),
        max_age,
    })
}

fn validate_raw_config(raw: RawRepoConfig, label: &'static str) -> Result<RepoConfig, ConfigError> {
    let mut env_set = BTreeSet::new();
    for var in raw.env {
        let norm = normalize_env_entry(&var, label)?;
        env_set.insert(norm);
    }

    let mut files_set = BTreeSet::new();
    for entry in raw.files {
        let norm = normalize_repo_rel_file(&entry, label, "files")?;
        files_set.insert(norm);
    }
    if files_set.len() > MAX_EXTRA_FILES_COUNT {
        return Err(ConfigError::InvalidField {
            label,
            field: "files",
            value: files_set.len().to_string(),
            reason: "too many entries (maximum 256)",
        });
    }

    let mut ignore_set = BTreeSet::new();
    for pattern in raw.ignore {
        let norm = normalize_ignore_pattern(&pattern, label)?;
        ignore_set.insert(norm);
    }

    let max_age = match raw.max_age {
        Some(raw_age) => Some(parse_max_age(&raw_age, label)?),
        None => None,
    };

    Ok(RepoConfig {
        env: env_set.into_iter().collect(),
        files: files_set.into_iter().collect(),
        ignore: ignore_set.into_iter().collect(),
        max_age,
    })
}

fn normalize_env_entry(raw: &str, label: &'static str) -> Result<String, ConfigError> {
    if raw.is_empty() {
        return Err(ConfigError::InvalidField {
            label,
            field: "env",
            value: raw.to_string(),
            reason: "variable name or pattern cannot be empty",
        });
    }
    if raw.contains('=') || raw.contains('\0') {
        return Err(ConfigError::InvalidField {
            label,
            field: "env",
            value: raw.to_string(),
            reason: "variable name or pattern cannot contain `=` or NUL",
        });
    }
    if INTERNAL_CONTROL_ENV_VARS.contains(&raw) {
        return Err(ConfigError::InvalidField {
            label,
            field: "env",
            value: raw.to_string(),
            reason: "internal dejatest control variable cannot be added to cache key",
        });
    }
    if raw.contains('*') {
        if raw.bytes().all(|b| b == b'*') {
            return Err(ConfigError::InvalidField {
                label,
                field: "env",
                value: raw.to_string(),
                reason: "pattern cannot be only wildcards (use a prefix/suffix like `APP_*`)",
            });
        }
        // Collapse repeated `*` into a single `*` so `APP_**` and `APP_*` normalize identically.
        let mut collapsed = String::with_capacity(raw.len());
        let mut prev_star = false;
        for ch in raw.chars() {
            if ch == '*' {
                if !prev_star {
                    collapsed.push('*');
                }
                prev_star = true;
            } else {
                collapsed.push(ch);
                prev_star = false;
            }
        }
        return Ok(collapsed);
    }
    Ok(raw.to_string())
}

fn parse_max_age(raw: &str, label: &'static str) -> Result<Duration, ConfigError> {
    let err = |reason: &'static str| ConfigError::InvalidField {
        label,
        field: "max_age",
        value: raw.to_string(),
        reason,
    };
    if !raw.is_ascii() || raw.len() < 2 {
        return Err(err(
            "expected positive integer followed by s, m, h, or d (e.g. \"24h\")",
        ));
    }
    let (digits, unit) = raw.split_at(raw.len() - 1);
    let multiplier: u64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => {
            return Err(err(
                "unit must be s, m, h, or d (e.g. \"30m\", \"24h\", \"7d\")",
            ));
        }
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err(
            "expected positive integer followed by s, m, h, or d (e.g. \"24h\")",
        ));
    }
    let count: u64 = digits
        .parse()
        .map_err(|_| err("duration value overflows maximum allowed age"))?;
    if count == 0 {
        return Err(err("duration must be at least 1s"));
    }
    let secs = count
        .checked_mul(multiplier)
        .filter(|&s| s <= MAX_AGE_LIMIT_SECS)
        .ok_or_else(|| err("duration exceeds maximum of 3650d"))?;
    Ok(Duration::from_secs(secs))
}

fn normalize_repo_rel_file(
    raw: &str,
    label: &'static str,
    field: &'static str,
) -> Result<PathBuf, ConfigError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "path cannot be empty or contain NUL",
        });
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "path must be relative to the repository root",
        });
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                return Err(ConfigError::InvalidField {
                    label,
                    field,
                    value: raw.to_string(),
                    reason: "path cannot contain `..`",
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ConfigError::InvalidField {
                    label,
                    field,
                    value: raw.to_string(),
                    reason: "path must be relative to the repository root",
                });
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "path must refer to a file inside the repository",
        });
    }
    Ok(normalized)
}

fn normalize_ignore_pattern(raw: &str, label: &'static str) -> Result<IgnoreRule, ConfigError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ConfigError::InvalidField {
            label,
            field: "ignore",
            value: raw.to_string(),
            reason: "pattern cannot be empty or contain NUL",
        });
    }
    let (negated, inner) = match raw.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    if inner.is_empty() {
        return Err(ConfigError::InvalidField {
            label,
            field: "ignore",
            value: raw.to_string(),
            reason: "negated pattern cannot be empty",
        });
    }
    if inner.starts_with('!') {
        return Err(ConfigError::InvalidField {
            label,
            field: "ignore",
            value: raw.to_string(),
            reason: "pattern cannot start with `!!`",
        });
    }
    if inner.starts_with(':') {
        return Err(ConfigError::InvalidField {
            label,
            field: "ignore",
            value: raw.to_string(),
            reason: "pattern cannot start with `:`",
        });
    }
    if inner.starts_with('/') || Path::new(inner).is_absolute() {
        return Err(ConfigError::InvalidField {
            label,
            field: "ignore",
            value: raw.to_string(),
            reason: "pattern must be relative to the repository root",
        });
    }
    let trimmed = inner.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Err(ConfigError::InvalidField {
            label,
            field: "ignore",
            value: raw.to_string(),
            reason: "pattern cannot target the entire repository root",
        });
    }
    if trimmed.split('/').any(|seg| seg == "..") {
        return Err(ConfigError::InvalidField {
            label,
            field: "ignore",
            value: raw.to_string(),
            reason: "pattern cannot contain `..`",
        });
    }
    // Expand trailing `/` to `/**` so wildcard directory patterns like `**/docs/`
    // match files inside those directories under git `:(top,glob)`.
    let pattern = if let Some(prefix) = trimmed.strip_suffix('/') {
        format!("{prefix}/**")
    } else {
        trimmed.to_string()
    };
    Ok(IgnoreRule { negated, pattern })
}

/// Resolve and validate CLI `--scope` paths relative to `repo.rel_cwd`.
///
/// Canonicalizes on-disk paths so intermediate symlinks (`link/../input`) and
/// final symlinks (`link -> backend`) always hash the real in-repository target
/// (plus the symlink entry itself when inside the repo). Validates every scope
/// before collapsing root coverage to an empty vector.
pub fn resolve_scopes(
    raw_scopes: &[OsString],
    repo: &GitRepo,
) -> Result<Vec<PathBuf>, ConfigError> {
    if raw_scopes.is_empty() {
        return Ok(Vec::new());
    }

    let canonical_wt = fs::canonicalize(&repo.work_tree).map_err(|source| ConfigError::Io {
        path: repo.work_tree.clone(),
        source,
    })?;
    let mut scopes = BTreeSet::new();
    let mut covers_root = false;

    for raw in raw_scopes {
        let raw_display = raw.to_string_lossy().into_owned();
        if raw.is_empty() || raw.as_encoded_bytes().contains(&0) {
            return Err(ConfigError::InvalidScope {
                raw: raw_display,
                reason: "scope path cannot be empty or contain NUL",
            });
        }

        let path = Path::new(raw);
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            repo.work_tree.join(&repo.rel_cwd).join(path)
        };

        let canonical_target = match fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(ConfigError::ScopeNotFound { raw: raw_display });
            }
            Err(source) => {
                return Err(ConfigError::Io {
                    path: candidate,
                    source,
                });
            }
        };

        let resolved_rel = canonical_target
            .strip_prefix(&canonical_wt)
            .map(Path::to_path_buf)
            .map_err(|_| ConfigError::ScopeOutsideRepo {
                raw: raw_display.clone(),
            })?;

        if is_git_internal(&resolved_rel) {
            return Err(ConfigError::InvalidScope {
                raw: raw_display,
                reason: "cannot scope to `.git`",
            });
        }

        if resolved_rel.as_os_str().is_empty() {
            covers_root = true;
            continue;
        }

        scopes.insert(resolved_rel.clone());

        // If the final path component itself is a symlink inside the repo
        // (e.g. `--scope link` where `link -> backend`), include the symlink
        // path too so retargeting `link` also invalidates the hash.
        if let Ok(link_abs) = canonicalize_parent_for_scope(&candidate)
            && let Ok(link_rel) = link_abs.strip_prefix(&canonical_wt)
            && !link_rel.as_os_str().is_empty()
            && link_rel != resolved_rel
            && !is_git_internal(link_rel)
            && fs::symlink_metadata(&link_abs).is_ok_and(|m| m.file_type().is_symlink())
        {
            scopes.insert(link_rel.to_path_buf());
        }
    }

    if covers_root {
        Ok(Vec::new())
    } else {
        Ok(scopes.into_iter().collect())
    }
}

fn is_git_internal(rel: &Path) -> bool {
    rel.components().next() == Some(Component::Normal(std::ffi::OsStr::new(".git")))
}

fn canonicalize_parent_for_scope(path: &Path) -> io::Result<PathBuf> {
    let Some(file_name) = path.file_name() else {
        return fs::canonicalize(path);
    };
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            Ok(fs::canonicalize(parent)?.join(file_name))
        }
        _ => fs::canonicalize(path),
    }
}

/// Result of hashing configured extra `files`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraFilesSnapshot {
    /// Combined SHA-256 hex digest when `files` is non-empty.
    pub digest: Option<String>,
    /// Configured file paths that do not exist on disk (or are dangling symlinks).
    pub missing: Vec<PathBuf>,
}

/// Hash the state, execute permissions, and contents of configured extra `files`
/// (typically gitignored files such as `.env`). Returns default (`digest: None`)
/// when `files` is empty.
pub fn hash_extra_files(
    work_tree: &Path,
    files: &[PathBuf],
) -> Result<ExtraFilesSnapshot, ConfigError> {
    if files.is_empty() {
        return Ok(ExtraFilesSnapshot::default());
    }

    let mut hasher = Sha256::new();
    let mut missing = Vec::new();
    let mut total_bytes: u64 = 0;
    update_len(&mut hasher, files.len());

    for rel in files {
        update_bytes(&mut hasher, rel.as_os_str().as_encoded_bytes());
        let full = work_tree.join(rel);

        let sym_meta = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                hasher.update([0u8]); // Absent
                missing.push(rel.clone());
                continue;
            }
            Err(source) => return Err(ConfigError::Io { path: full, source }),
        };

        if sym_meta.file_type().is_symlink() {
            let target = fs::read_link(&full).map_err(|source| ConfigError::Io {
                path: full.clone(),
                source,
            })?;
            match fs::metadata(&full) {
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    hasher.update([2u8]); // Dangling symlink
                    update_bytes(&mut hasher, target.as_os_str().as_encoded_bytes());
                    missing.push(rel.clone());
                }
                Err(source) => return Err(ConfigError::Io { path: full, source }),
                Ok(target_meta) => {
                    if !target_meta.is_file() {
                        return Err(ConfigError::NotARegularFile { path: full });
                    }
                    let (content_digest, _read_len) = hash_regular_file_checked(
                        &full,
                        &target_meta,
                        MAX_EXTRA_FILE_BYTES,
                        &mut total_bytes,
                        MAX_TOTAL_EXTRA_FILE_BYTES,
                    )?;
                    hasher.update([3u8]); // Symlink to regular file
                    hasher.update([exec_mode_byte(&target_meta)]);
                    update_bytes(&mut hasher, target.as_os_str().as_encoded_bytes());
                    hasher.update(content_digest);
                }
            }
        } else if sym_meta.is_file() {
            let (content_digest, _read_len) = hash_regular_file_checked(
                &full,
                &sym_meta,
                MAX_EXTRA_FILE_BYTES,
                &mut total_bytes,
                MAX_TOTAL_EXTRA_FILE_BYTES,
            )?;
            hasher.update([1u8]); // Regular file
            hasher.update([exec_mode_byte(&sym_meta)]);
            hasher.update(content_digest);
        } else {
            return Err(ConfigError::NotARegularFile { path: full });
        }
    }

    Ok(ExtraFilesSnapshot {
        digest: Some(digest_to_hex(hasher.finalize().as_slice())),
        missing,
    })
}

/// Hash an in-repository executable (referenced by its worktree-relative canonical
/// path) so filtered runs (`--scope` / `ignore`) still invalidate when a runner
/// script outside the scope is edited or loses execute permissions.
pub fn hash_in_repo_program(
    work_tree: &Path,
    canonical_rel: &Path,
) -> Result<Option<String>, ConfigError> {
    if !canonical_rel.is_relative() {
        return Ok(None);
    }
    let full = work_tree.join(canonical_rel);
    let meta = match fs::metadata(&full) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Err(ConfigError::NotARegularFile { path: full }),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(source) => return Err(ConfigError::Io { path: full, source }),
    };
    let mut total = 0u64;
    let (digest, _) = hash_regular_file_checked(
        &full,
        &meta,
        MAX_PROGRAM_FILE_BYTES,
        &mut total,
        MAX_PROGRAM_FILE_BYTES,
    )?;
    let mut hasher = Sha256::new();
    hasher.update([exec_mode_byte(&meta)]);
    hasher.update(digest);
    Ok(Some(digest_to_hex(hasher.finalize().as_slice())))
}

fn hash_regular_file_checked(
    path: &Path,
    meta: &fs::Metadata,
    per_file_limit: u64,
    running_total: &mut u64,
    total_limit: u64,
) -> Result<([u8; 32], u64), ConfigError> {
    if meta.len() > per_file_limit {
        return Err(ConfigError::TooLarge {
            path: path.to_path_buf(),
            limit_bytes: per_file_limit,
        });
    }
    let remaining_budget = total_limit.saturating_sub(*running_total);
    let effective_limit = per_file_limit.min(remaining_budget);
    let (digest, read_bytes) =
        hash_regular_file(path, effective_limit, per_file_limit, total_limit)?;
    *running_total = running_total.saturating_add(read_bytes);
    Ok((digest, read_bytes))
}

#[cfg(unix)]
fn exec_mode_byte(meta: &fs::Metadata) -> u8 {
    use std::os::unix::fs::PermissionsExt;
    u8::try_from(meta.permissions().mode() & 0o111).unwrap_or(0)
}

#[cfg(not(unix))]
fn exec_mode_byte(_meta: &fs::Metadata) -> u8 {
    0
}

fn read_bounded_file(path: &Path, limit: u64) -> Result<Vec<u8>, ConfigError> {
    let file = File::open(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > limit {
        return Err(ConfigError::TooLarge {
            path: path.to_path_buf(),
            limit_bytes: limit,
        });
    }
    Ok(buf)
}

fn hash_regular_file(
    path: &Path,
    effective_limit: u64,
    per_file_limit: u64,
    total_limit: u64,
) -> Result<([u8; 32], u64), ConfigError> {
    let mut file = File::open(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if total > effective_limit {
            let reported_limit = if total > per_file_limit {
                per_file_limit
            } else {
                total_limit
            };
            return Err(ConfigError::TooLarge {
                path: path.to_path_buf(),
                limit_bytes: reported_limit,
            });
        }
        hasher.update(&buf[..n]);
    }
    Ok((hasher.finalize().into(), total))
}

fn update_len(hasher: &mut Sha256, len: usize) {
    let len_u64 = u64::try_from(len).expect("length fits in u64");
    hasher.update(len_u64.to_le_bytes());
}

fn update_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    update_len(hasher, bytes.len());
    hasher.update(bytes);
}

fn sha256_hex(bytes: &[u8]) -> String {
    digest_to_hex(Sha256::digest(bytes).as_slice())
}

fn digest_to_hex(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "dejatest-config-test-{label}-{}-{seq}",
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

    #[test]
    fn config_parsing_validation_and_extra_file_hashing() {
        let tmp = TempDir::new("parse");

        // Missing config file yields empty default with no digest.
        let empty = RepoConfig::load(&tmp.0).unwrap();
        assert_eq!(empty, LoadedConfig::default());

        // Valid config deduplicates, normalizes, and sorts fields.
        fs::write(
            tmp.0.join(CONFIG_FILE_NAME),
            r#"
env = ["REDIS_URL", "DB_URL", "DB_URL", "DATASETS_**"]
files = ["./.env", "sub/local.env", ".env"]
ignore = ["./docs/", "**/*.md", "docs/"]
max_age = "24h"
"#,
        )
        .unwrap();
        let loaded = RepoConfig::load(&tmp.0).unwrap();
        assert!(loaded.digests.repo.is_some());
        assert!(loaded.digests.local.is_none());
        assert_eq!(loaded.config.env, vec!["DATASETS_*", "DB_URL", "REDIS_URL"]);
        assert_eq!(loaded.config.env_patterns(), vec!["DATASETS_*"]);
        assert_eq!(
            loaded.config.files,
            vec![PathBuf::from(".env"), PathBuf::from("sub/local.env")]
        );
        assert_eq!(
            loaded.config.ignore,
            vec![
                IgnoreRule::exclude("**/*.md"),
                IgnoreRule::exclude("docs/**"),
            ]
        );
        assert_eq!(loaded.config.max_age, Some(Duration::from_secs(24 * 3_600)));

        // Personal local config in `<common_dir>/dejatest/config.toml` merges with repo config,
        // including `!` ignore exceptions overriding repo-level ignore rules and literal `./!dir/`.
        let common_dir = tmp.0.join(".git");
        fs::create_dir_all(common_dir.join("dejatest")).unwrap();
        fs::write(
            common_dir.join(LOCAL_CONFIG_REL_PATH),
            r#"
env = ["API_KEY", "DB_URL"]
files = [".env.local"]
ignore = ["notes/", "./!literal/", "!./docs/fixtures/"]
max_age = "30m"
"#,
        )
        .unwrap();
        let merged = RepoConfig::load_for_repo(&tmp.0, &common_dir).unwrap();
        assert!(merged.digests.repo.is_some());
        assert!(merged.digests.local.is_some());
        assert_eq!(
            merged.config.env,
            vec!["API_KEY", "DATASETS_*", "DB_URL", "REDIS_URL"]
        );
        assert_eq!(
            merged.config.files,
            vec![
                PathBuf::from(".env"),
                PathBuf::from(".env.local"),
                PathBuf::from("sub/local.env"),
            ]
        );
        assert_eq!(
            merged.config.ignore,
            vec![
                IgnoreRule::exclude("!literal/**"),
                IgnoreRule::exclude("**/*.md"),
                IgnoreRule::exclude("docs/**"),
                IgnoreRule::exclude("notes/**"),
                IgnoreRule::include("docs/fixtures/**"),
            ]
        );
        assert_eq!(
            merged.config.max_age,
            Some(Duration::from_secs(30 * 60)),
            "shorter max_age must win on merge"
        );

        // Merged `files` count enforces the 256-entry cap across both config files.
        let repo_many = RepoConfig {
            files: (0..200).map(|i| PathBuf::from(format!("r_{i}"))).collect(),
            ..RepoConfig::default()
        };
        let local_many = RepoConfig {
            files: (0..100).map(|i| PathBuf::from(format!("l_{i}"))).collect(),
            ..RepoConfig::default()
        };
        assert!(merge_configs(repo_many, local_many).is_err());

        // Invalid configs (unknown field, escaping file path, pathspec magic, bad exit code) are rejected.
        let bad_configs = [
            ("unknown field", r#"envs = ["FOO"]"#),
            ("empty env", r#"env = [""]"#),
            ("env with equals", r#"env = ["A=B"]"#),
            ("wildcard-only env", r#"env = ["*"]"#),
            ("double-wildcard-only env", r#"env = ["**"]"#),
            ("internal control env", r#"env = ["DEJATEST_VERBOSE"]"#),
            ("escaping file", r#"files = ["../secret"]"#),
            ("absolute file", r#"files = ["/etc/passwd"]"#),
            ("dot file", r#"files = ["."]"#),
            ("pathspec magic", r#"ignore = [":(icase)docs"]"#),
            ("absolute ignore", r#"ignore = ["/docs"]"#),
            ("escaping ignore", r#"ignore = ["../docs"]"#),
            ("bare bang ignore", r#"ignore = ["!"]"#),
            ("double bang ignore", r#"ignore = ["docs/", "!!docs/a"]"#),
            ("negated root ignore", r#"ignore = ["docs/", "!."]"#),
            ("negated magic ignore", r#"ignore = ["docs/", "!:docs"]"#),
            ("empty max_age", r#"max_age = """#),
            ("zero max_age", r#"max_age = "0h""#),
            ("unitless max_age", r#"max_age = "60""#),
            ("bad unit max_age", r#"max_age = "1y""#),
            ("negative max_age", r#"max_age = "-5m""#),
            ("non-ascii max_age", r#"max_age = "24ｈ""#),
            ("excessive max_age", r#"max_age = "4000d""#),
        ];
        for (label, content) in bad_configs {
            fs::write(tmp.0.join(CONFIG_FILE_NAME), content).unwrap();
            assert!(
                RepoConfig::load(&tmp.0).is_err(),
                "expected config rejection for: {label}"
            );
        }

        // Extra file hashing distinguishes absent, present, edited, exec bit, and symlink states,
        // and reports missing/dangling entries.
        let files = vec![PathBuf::from(".env")];
        let snap_absent = hash_extra_files(&tmp.0, &files).unwrap();
        let h_absent = snap_absent.digest.unwrap();
        assert_eq!(snap_absent.missing, vec![PathBuf::from(".env")]);
        fs::write(tmp.0.join(".env"), "A=1\n").unwrap();
        let snap_v1 = hash_extra_files(&tmp.0, &files).unwrap();
        let h_v1 = snap_v1.digest.unwrap();
        assert_eq!(snap_v1.missing, Vec::<PathBuf>::new());
        fs::write(tmp.0.join(".env"), "A=2\n").unwrap();
        let h_v2 = hash_extra_files(&tmp.0, &files).unwrap().digest.unwrap();
        assert_ne!(h_absent, h_v1);
        assert_ne!(h_v1, h_v2);

        // Path beneath a regular file (NotADirectory) hashes as absent rather than erroring.
        let snap_not_dir = hash_extra_files(&tmp.0, &[PathBuf::from(".env/child")]).unwrap();
        assert!(snap_not_dir.digest.is_some());
        assert_eq!(snap_not_dir.missing, vec![PathBuf::from(".env/child")]);

        // Directory in `files` is rejected.
        fs::create_dir(tmp.0.join("dir_entry")).unwrap();
        assert!(matches!(
            hash_extra_files(&tmp.0, &[PathBuf::from("dir_entry")]),
            Err(ConfigError::NotARegularFile { .. })
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::set_permissions(tmp.0.join(".env"), fs::Permissions::from_mode(0o644)).unwrap();
            let h_noexec = hash_extra_files(&tmp.0, &files).unwrap().digest.unwrap();
            fs::set_permissions(tmp.0.join(".env"), fs::Permissions::from_mode(0o755)).unwrap();
            let h_exec = hash_extra_files(&tmp.0, &files).unwrap().digest.unwrap();
            assert_ne!(
                h_noexec, h_exec,
                "execute permission must change extra file hash"
            );

            fs::remove_file(tmp.0.join(".env")).unwrap();
            symlink(tmp.0.join("missing-target"), tmp.0.join(".env")).unwrap();
            let snap_dangling = hash_extra_files(&tmp.0, &files).unwrap();
            let h_dangling = snap_dangling.digest.unwrap();
            assert_eq!(snap_dangling.missing, vec![PathBuf::from(".env")]);
            assert_ne!(h_dangling, h_absent);

            fs::write(tmp.0.join("missing-target"), "A=1\n").unwrap();
            let snap_symlink = hash_extra_files(&tmp.0, &files).unwrap();
            let h_symlink_file = snap_symlink.digest.unwrap();
            assert_eq!(snap_symlink.missing, Vec::<PathBuf>::new());
            assert_ne!(h_symlink_file, h_dangling);
        }
    }

    #[test]
    fn scope_resolution_rules() {
        let tmp = TempDir::new("scopes");
        fs::create_dir_all(tmp.0.join("services/auth")).unwrap();
        fs::create_dir_all(tmp.0.join("libs/shared")).unwrap();
        fs::create_dir_all(tmp.0.join("base/dir")).unwrap();
        fs::write(tmp.0.join("base/input"), "real\n").unwrap();
        fs::create_dir_all(tmp.0.join(".git")).unwrap();

        let repo = GitRepo {
            work_tree: tmp.0.clone(),
            git_dir: tmp.0.join(".git"),
            common_dir: tmp.0.join(".git"),
            index_path: tmp.0.join(".git/index"),
            rel_cwd: PathBuf::from("services/auth/"),
        };

        // Relative from subdir resolves against rel_cwd, deduplicates, and sorts.
        let resolved = resolve_scopes(
            &[
                OsString::from("."),
                OsString::from("../../libs/shared"),
                OsString::from("./"),
            ],
            &repo,
        )
        .unwrap();
        assert_eq!(
            resolved,
            vec![PathBuf::from("libs/shared"), PathBuf::from("services/auth")]
        );

        // Resolving to repo root collapses to full repo, but still validates later args.
        assert_eq!(
            resolve_scopes(&[OsString::from("../..")], &repo).unwrap(),
            Vec::<PathBuf>::new()
        );
        assert!(matches!(
            resolve_scopes(
                &[OsString::from("../.."), OsString::from("../../..")],
                &repo
            ),
            Err(ConfigError::ScopeOutsideRepo { .. })
        ));

        // Escaping repo root, missing paths, and `.git` are rejected.
        assert!(matches!(
            resolve_scopes(&[OsString::from("../../..")], &repo),
            Err(ConfigError::ScopeOutsideRepo { .. })
        ));
        assert!(matches!(
            resolve_scopes(&[OsString::from("nonexistent")], &repo),
            Err(ConfigError::ScopeNotFound { .. })
        ));
        assert!(matches!(
            resolve_scopes(&[OsString::from("../../.git")], &repo),
            Err(ConfigError::InvalidScope { .. })
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root_repo = GitRepo {
                rel_cwd: PathBuf::new(),
                ..repo
            };
            symlink(tmp.0.join("base/dir"), tmp.0.join("link")).unwrap();
            // `link/../input` resolves through symlink to `base/input`.
            assert_eq!(
                resolve_scopes(&[OsString::from("link/../input")], &root_repo).unwrap(),
                vec![PathBuf::from("base/input")]
            );
            // Direct symlink scope includes both the resolved target and the link itself.
            assert_eq!(
                resolve_scopes(&[OsString::from("link")], &root_repo).unwrap(),
                vec![PathBuf::from("base/dir"), PathBuf::from("link")]
            );
        }
    }
}
