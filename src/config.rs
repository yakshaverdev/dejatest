use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::git::{GitRepo, sanitize_terminal_text};
use crate::key::{is_internal_control_env, wildcard_match};
use crate::remote::{RawRemoteConfig, RemoteConfig, merge_remote_configs, validate_raw_remote};

/// Optional committed repository configuration file at the git worktree root.
pub const CONFIG_FILE_NAME: &str = ".dejatest.toml";

/// Optional personal per-repository configuration file inside `<git-common-dir>`,
/// shared across all worktrees without touching tracked or untracked repo files.
pub const LOCAL_CONFIG_REL_PATH: &str = "dejatest/config.toml";

/// Human-readable display label for the personal local config file.
pub const LOCAL_CONFIG_DISPLAY_LABEL: &str = "<git-common-dir>/dejatest/config.toml";

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_EXTRA_FILES_COUNT: usize = 256;
const MAX_RULES: usize = 256;
const MAX_PATHS_PER_SCOPE: usize = 256;
const MAX_COMMAND_TOKENS: usize = 64;
const MAX_COMMAND_TOKEN_BYTES: usize = 1024;
const MAX_SYMLINK_HOPS: usize = 40;
const MAX_EXTRA_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_EXTRA_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_PROGRAM_FILE_BYTES: u64 = 64 * 1024 * 1024;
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

/// Distinguishes bare `PATH` commands (`test`), relative path invocations
/// (`./test`, `scripts/e2e.sh`), and absolute paths (`/bin/cat`) so rules never
/// confuse a local script with a system command or vice versa.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProgMatchKind {
    #[default]
    Bare,
    Relative,
    Absolute,
}

/// Conditional per-directory / per-command rule from `[[rules]]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigRule {
    pub cwd: Option<PathBuf>,
    pub command: Option<Vec<String>>,
    pub command_prog_kind: ProgMatchKind,
    pub env: Vec<String>,
    pub files: Vec<PathBuf>,
    pub ignore: Vec<IgnoreRule>,
    pub scope: Vec<PathBuf>,
    pub max_age: Option<Duration>,
    pub cache: Option<bool>,
    pub remote: Option<bool>,
}

impl ConfigRule {
    /// Returns true if this rule applies to `rel_cwd` and `command`.
    #[must_use]
    pub fn matches(&self, rel_cwd: &Path, command: &[OsString]) -> bool {
        if let Some(rule_cwd) = &self.cwd
            && !rel_cwd.starts_with(rule_cwd)
        {
            return false;
        }
        if let Some(rule_cmd) = &self.command {
            if command.len() < rule_cmd.len() {
                return false;
            }
            for (idx, pat) in rule_cmd.iter().enumerate() {
                let raw = command[idx].as_encoded_bytes();
                if idx == 0 {
                    let (inv_kind, inv_norm) = normalize_program_bytes(raw);
                    if inv_kind != self.command_prog_kind
                        || !wildcard_match(pat.as_bytes(), &inv_norm)
                    {
                        return false;
                    }
                } else if !wildcard_match(pat.as_bytes(), raw) {
                    return false;
                }
            }
        }
        true
    }

    /// Short human-readable label for `--verbose` and `dejatest explain`.
    #[must_use]
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(cwd) = &self.cwd {
            parts.push(format!(
                "cwd={}",
                sanitize_terminal_text(&cwd.to_string_lossy())
            ));
        }
        if let Some(cmd) = &self.command {
            let formatted: Vec<String> = cmd
                .iter()
                .enumerate()
                .map(|(idx, tok)| {
                    let raw = if idx == 0
                        && self.command_prog_kind == ProgMatchKind::Relative
                        && !tok.contains('/')
                    {
                        format!("./{tok}")
                    } else {
                        tok.clone()
                    };
                    let clean = sanitize_terminal_text(&raw);
                    if clean.is_empty() || clean.chars().any(char::is_whitespace) {
                        format!("'{clean}'")
                    } else {
                        clean
                    }
                })
                .collect();
            parts.push(format!("command={}", formatted.join(" ")));
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoConfig {
    pub env: Vec<String>,
    pub files: Vec<PathBuf>,
    pub ignore: Vec<IgnoreRule>,
    pub max_age: Option<Duration>,
    pub remote: RemoteConfig,
    pub rules: Vec<ConfigRule>,
}

/// Effective configuration for a single invocation after merging top-level
/// settings with every matching `[[rules]]` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveConfig {
    pub env: Vec<String>,
    /// Exact positive env variable names explicitly requested by matching rules,
    /// which override any top-level `!VAR` / `!GLOB*` exclusions.
    pub rule_env_exact: Vec<String>,
    pub files: Vec<PathBuf>,
    pub ignore: Vec<IgnoreRule>,
    pub max_age: Option<Duration>,
    pub scope: Vec<PathBuf>,
    pub cache_disabled_by: Vec<String>,
    pub remote_disabled_by: Vec<String>,
    pub matched_rules: Vec<String>,
}

impl EffectiveConfig {
    /// Return wildcard patterns (`*`) and `!` exclusion rules from `env` that
    /// alter which variables are hashed into the cache key.
    #[must_use]
    pub fn env_patterns(&self) -> Vec<String> {
        env_patterns_of(&self.env)
    }

    #[must_use]
    pub fn is_cache_disabled(&self) -> bool {
        !self.cache_disabled_by.is_empty()
    }

    #[must_use]
    pub fn is_remote_disabled(&self) -> bool {
        !self.remote_disabled_by.is_empty()
    }
}

impl RepoConfig {
    /// Return wildcard patterns (`*`) and `!` exclusion rules from top-level `env`.
    #[must_use]
    pub fn env_patterns(&self) -> Vec<String> {
        env_patterns_of(&self.env)
    }

    /// Merge top-level settings with every matching rule for `(rel_cwd, command)`.
    ///
    /// List fields (`env`, `files`, `ignore`, `scope`) merge as sorted unions,
    /// exact positive `env` names from matching rules override top-level `!`
    /// exclusions, the shortest `max_age` wins, and any matching `cache = false`
    /// disables caching for the invocation (skipping effective `files`/`scope`
    /// cap checks). When `cli_scope_override` is true, combined rule `scope`
    /// paths are ignored.
    pub fn resolve_for_run(
        &self,
        rel_cwd: &Path,
        command: &[OsString],
        cli_scope_override: bool,
    ) -> Result<EffectiveConfig, ConfigError> {
        let mut env: BTreeSet<String> = self.env.iter().cloned().collect();
        let mut rule_env_exact: BTreeSet<String> = BTreeSet::new();
        let mut files: BTreeSet<PathBuf> = self.files.iter().cloned().collect();
        let mut ignore: BTreeSet<IgnoreRule> = self.ignore.iter().cloned().collect();
        let mut scope: BTreeSet<PathBuf> = BTreeSet::new();
        let mut max_age = self.max_age;
        let mut matched_rules: Vec<String> = Vec::new();
        let mut cache_disabled_by: Vec<String> = Vec::new();
        let mut remote_disabled_by: Vec<String> = Vec::new();

        for rule in &self.rules {
            if !rule.matches(rel_cwd, command) {
                continue;
            }
            let label = rule.display_label();
            if !matched_rules.contains(&label) {
                matched_rules.push(label.clone());
            }
            if rule.cache == Some(false) && !cache_disabled_by.contains(&label) {
                cache_disabled_by.push(label.clone());
            }
            if rule.remote == Some(false) && !remote_disabled_by.contains(&label) {
                remote_disabled_by.push(label);
            }
            for entry in &rule.env {
                env.insert(entry.clone());
                if !entry.starts_with('!') && !entry.contains('*') {
                    rule_env_exact.insert(entry.clone());
                }
            }
            files.extend(rule.files.iter().cloned());
            ignore.extend(rule.ignore.iter().cloned());
            if !cli_scope_override {
                scope.extend(rule.scope.iter().cloned());
            }
            max_age = min_duration(max_age, rule.max_age);
        }

        if !cache_disabled_by.is_empty() {
            return Ok(EffectiveConfig {
                cache_disabled_by,
                remote_disabled_by,
                matched_rules,
                ..EffectiveConfig::default()
            });
        }

        if files.len() > MAX_EXTRA_FILES_COUNT {
            return Err(ConfigError::InvalidField {
                label: "config",
                field: "rules.files",
                value: files.len().to_string(),
                reason: "effective config has too many `files` entries (maximum 256)",
            });
        }
        if !cli_scope_override && scope.len() > MAX_PATHS_PER_SCOPE {
            return Err(ConfigError::InvalidField {
                label: "config",
                field: "rules.scope",
                value: scope.len().to_string(),
                reason: "effective config has too many `scope` paths (maximum 256)",
            });
        }

        Ok(EffectiveConfig {
            env: env.into_iter().collect(),
            rule_env_exact: rule_env_exact.into_iter().collect(),
            files: files.into_iter().collect(),
            ignore: ignore.into_iter().collect(),
            max_age,
            scope: scope.into_iter().collect(),
            cache_disabled_by,
            remote_disabled_by,
            matched_rules,
        })
    }
}

fn env_patterns_of(env: &[String]) -> Vec<String> {
    env.iter()
        .filter(|entry| entry.contains('*') || entry.starts_with('!'))
        .cloned()
        .collect()
}

fn min_duration(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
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
    #[serde(default)]
    remote: RawRemoteConfig,
    #[serde(default)]
    rules: Vec<RawRule>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    command: Option<Vec<String>>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    scope: Option<Vec<String>>,
    #[serde(default)]
    max_age: Option<String>,
    #[serde(default)]
    cache: Option<bool>,
    #[serde(default)]
    remote: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeSource {
    Cli,
    Rule,
}

impl ScopeSource {
    fn label(self) -> &'static str {
        match self {
            Self::Cli => "--scope",
            Self::Rule => "rule `scope`",
        }
    }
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
        source: ScopeSource,
        raw: String,
    },
    ScopeNotFound {
        source: ScopeSource,
        raw: String,
    },
    InvalidScope {
        source: ScopeSource,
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
            Self::ScopeOutsideRepo { source, raw } => {
                write!(
                    f,
                    "invalid {} `{raw}`: path escapes repository root",
                    source.label()
                )
            }
            Self::ScopeNotFound { source, raw } => {
                write!(
                    f,
                    "invalid {} `{raw}`: path does not exist in repository",
                    source.label()
                )
            }
            Self::InvalidScope {
                source,
                raw,
                reason,
            } => {
                write!(f, "invalid {} `{raw}`: {reason}", source.label())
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
    /// sorted, deduplicated union and rules from both files are combined.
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
    let raw: RawRepoConfig = toml::from_str(&text).map_err(|err| {
        // Never echo raw TOML source lines or rejected string values (which
        // could contain accidentally pasted credentials).
        let safe_msg = sanitize_toml_error_message(err.message());
        let detail = if let Some(span) = err.span() {
            let line = text[..span.start.min(text.len())]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            format!("line {line}: {safe_msg}")
        } else {
            safe_msg
        };
        ConfigError::Parse { label, detail }
    })?;
    let config = validate_raw_config(raw, label)?;
    Ok((config, raw_sha256))
}

fn sanitize_toml_error_message(msg: &str) -> String {
    if let Some(start) = msg.find("invalid type: ")
        && let Some(exp_idx) = msg.rfind(", expected ")
        && exp_idx > start + "invalid type: ".len()
    {
        let mut out = String::with_capacity(msg.len());
        out.push_str(&msg[..start]);
        out.push_str("invalid type: <redacted>");
        out.push_str(&msg[exp_idx..]);
        if !out.contains('"') && !out.contains('\'') {
            return out;
        }
    }
    if msg.contains('"') || msg.contains('\'') {
        "invalid TOML syntax or field value".to_string()
    } else {
        msg.to_string()
    }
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
    let max_age = min_duration(repo.max_age, local.max_age);
    let remote = merge_remote_configs(repo.remote, local.remote);
    let mut rules = repo.rules;
    rules.extend(local.rules);
    if rules.len() > MAX_RULES {
        return Err(ConfigError::InvalidField {
            label: LOCAL_CONFIG_DISPLAY_LABEL,
            field: "rules",
            value: rules.len().to_string(),
            reason: "merged config has too many rules (maximum 256)",
        });
    }
    Ok(RepoConfig {
        env: env.into_iter().collect(),
        files: files.into_iter().collect(),
        ignore: ignore.into_iter().collect(),
        max_age,
        remote,
        rules,
    })
}

fn validate_raw_config(raw: RawRepoConfig, label: &'static str) -> Result<RepoConfig, ConfigError> {
    let mut env_set = BTreeSet::new();
    for var in raw.env {
        env_set.insert(normalize_env_entry(&var, label, "env")?);
    }

    let mut files_set = BTreeSet::new();
    for entry in raw.files {
        files_set.insert(normalize_repo_rel_file(&entry, label, "files")?);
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
        ignore_set.insert(normalize_ignore_pattern(&pattern, label, "ignore")?);
    }

    let max_age = match raw.max_age {
        Some(raw_age) => Some(parse_max_age(&raw_age, label, "max_age")?),
        None => None,
    };

    let remote = validate_raw_remote(raw.remote, label)?;

    if raw.rules.len() > MAX_RULES {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules",
            value: raw.rules.len().to_string(),
            reason: "too many rules (maximum 256)",
        });
    }
    let mut rules = Vec::with_capacity(raw.rules.len());
    for (idx, raw_rule) in raw.rules.into_iter().enumerate() {
        rules.push(validate_raw_rule(raw_rule, idx + 1, label)?);
    }

    Ok(RepoConfig {
        env: env_set.into_iter().collect(),
        files: files_set.into_iter().collect(),
        ignore: ignore_set.into_iter().collect(),
        max_age,
        remote,
        rules,
    })
}

fn validate_raw_rule(
    raw: RawRule,
    index: usize,
    label: &'static str,
) -> Result<ConfigRule, ConfigError> {
    if raw.cwd.is_none() && raw.command.is_none() {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules",
            value: format!("#{index}"),
            reason: "rule must set `cwd`, `command`, or both",
        });
    }

    let cwd = match raw.cwd {
        Some(raw_cwd) => Some(normalize_rule_cwd(&raw_cwd, label)?),
        None => None,
    };
    let (command, command_prog_kind) = match raw.command {
        Some(raw_cmd) => {
            let (cmd, prog_kind) = normalize_rule_command(raw_cmd, label)?;
            (Some(cmd), prog_kind)
        }
        None => (None, ProgMatchKind::Bare),
    };

    let mut env_set = BTreeSet::new();
    for var in raw.env {
        env_set.insert(normalize_env_entry(&var, label, "rules.env")?);
    }

    let mut files_set = BTreeSet::new();
    for entry in raw.files {
        files_set.insert(normalize_repo_rel_file(&entry, label, "rules.files")?);
    }
    if files_set.len() > MAX_EXTRA_FILES_COUNT {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.files",
            value: files_set.len().to_string(),
            reason: "too many entries (maximum 256)",
        });
    }

    let mut ignore_set = BTreeSet::new();
    for pattern in raw.ignore {
        ignore_set.insert(normalize_ignore_pattern(&pattern, label, "rules.ignore")?);
    }

    let scope = match raw.scope {
        None => Vec::new(),
        Some(raw_paths) => {
            if raw_paths.is_empty() {
                return Err(ConfigError::InvalidField {
                    label,
                    field: "rules.scope",
                    value: format!("#{index}"),
                    reason: "rule scope path list cannot be empty",
                });
            }
            let mut path_set = BTreeSet::new();
            for entry in raw_paths {
                let norm = normalize_scope_entry(&entry, label)?;
                if is_git_internal(&norm) {
                    return Err(ConfigError::InvalidField {
                        label,
                        field: "rules.scope",
                        value: entry,
                        reason: "rule scope cannot include `.git`",
                    });
                }
                path_set.insert(norm);
            }
            if path_set.len() > MAX_PATHS_PER_SCOPE {
                return Err(ConfigError::InvalidField {
                    label,
                    field: "rules.scope",
                    value: path_set.len().to_string(),
                    reason: "rule scope has too many paths (maximum 256)",
                });
            }
            path_set.into_iter().collect()
        }
    };

    let max_age = match raw.max_age {
        Some(raw_age) => Some(parse_max_age(&raw_age, label, "rules.max_age")?),
        None => None,
    };

    Ok(ConfigRule {
        cwd,
        command,
        command_prog_kind,
        env: env_set.into_iter().collect(),
        files: files_set.into_iter().collect(),
        ignore: ignore_set.into_iter().collect(),
        scope,
        max_age,
        cache: raw.cache,
        remote: raw.remote,
    })
}

fn normalize_rule_cwd(raw: &str, label: &'static str) -> Result<PathBuf, ConfigError> {
    if raw.contains('*') {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.cwd",
            value: raw.to_string(),
            reason: "directory path cannot contain `*` (use a literal repo-relative directory)",
        });
    }
    let norm = normalize_scope_entry(raw, label).map_err(|err| match err {
        ConfigError::InvalidField { value, reason, .. } => ConfigError::InvalidField {
            label,
            field: "rules.cwd",
            value,
            reason,
        },
        other => other,
    })?;
    if norm == Path::new(".") {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.cwd",
            value: raw.to_string(),
            reason: "omit `cwd` to match the entire repository",
        });
    }
    if is_git_internal(&norm) {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.cwd",
            value: raw.to_string(),
            reason: "path cannot include `.git`",
        });
    }
    Ok(norm)
}

fn normalize_rule_command(
    raw_cmd: Vec<String>,
    label: &'static str,
) -> Result<(Vec<String>, ProgMatchKind), ConfigError> {
    if raw_cmd.is_empty() {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.command",
            value: "[]".to_string(),
            reason: "command matcher cannot be empty",
        });
    }
    if raw_cmd.len() > MAX_COMMAND_TOKENS {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.command",
            value: raw_cmd.len().to_string(),
            reason: "command matcher has too many tokens (maximum 64)",
        });
    }
    let mut normalized = Vec::with_capacity(raw_cmd.len());
    let mut prog_kind = ProgMatchKind::Bare;
    for (idx, tok) in raw_cmd.into_iter().enumerate() {
        if tok.contains('\0') {
            return Err(ConfigError::InvalidField {
                label,
                field: "rules.command",
                value: tok,
                reason: "command token cannot contain NUL",
            });
        }
        if tok.len() > MAX_COMMAND_TOKEN_BYTES {
            return Err(ConfigError::InvalidField {
                label,
                field: "rules.command",
                value: format!("({} bytes)", tok.len()),
                reason: "command token exceeds maximum length of 1024 bytes",
            });
        }
        let cleaned = if idx == 0 {
            let (kind, norm_bytes) = normalize_program_bytes(tok.as_bytes());
            let norm = String::from_utf8(norm_bytes).expect("valid UTF-8 slice");
            if norm.is_empty() || norm == "." {
                return Err(ConfigError::InvalidField {
                    label,
                    field: "rules.command",
                    value: tok,
                    reason: "command program cannot be empty",
                });
            }
            prog_kind = kind;
            collapse_stars(&norm)
        } else {
            collapse_stars(&tok)
        };
        normalized.push(cleaned);
    }
    Ok((normalized, prog_kind))
}

fn normalize_program_bytes(raw: &[u8]) -> (ProgMatchKind, Vec<u8>) {
    if raw.starts_with(b"/") {
        return (ProgMatchKind::Absolute, collapse_slashes(raw));
    }
    if raw.contains(&b'/') {
        let mut bytes = raw;
        while let Some(mut rest) = bytes.strip_prefix(b"./") {
            while let Some(after) = rest.strip_prefix(b"/") {
                rest = after;
            }
            if rest.is_empty() {
                return (ProgMatchKind::Relative, Vec::new());
            }
            bytes = rest;
        }
        return (ProgMatchKind::Relative, collapse_slashes(bytes));
    }
    (ProgMatchKind::Bare, raw.to_vec())
}

fn collapse_slashes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut prev_slash = false;
    for &b in raw {
        if b == b'/' {
            if !prev_slash {
                out.push(b);
            }
            prev_slash = true;
        } else {
            out.push(b);
            prev_slash = false;
        }
    }
    out
}

fn collapse_stars(input: &str) -> String {
    if !input.contains("**") {
        return input.to_string();
    }
    let mut collapsed = String::with_capacity(input.len());
    let mut prev_star = false;
    for ch in input.chars() {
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
    collapsed
}

fn normalize_scope_entry(raw: &str, label: &'static str) -> Result<PathBuf, ConfigError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.scope",
            value: raw.to_string(),
            reason: "path cannot be empty or contain NUL",
        });
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(ConfigError::InvalidField {
            label,
            field: "rules.scope",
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
                    field: "rules.scope",
                    value: raw.to_string(),
                    reason: "path cannot contain `..`",
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ConfigError::InvalidField {
                    label,
                    field: "rules.scope",
                    value: raw.to_string(),
                    reason: "path must be relative to the repository root",
                });
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        Ok(PathBuf::from("."))
    } else {
        Ok(normalized)
    }
}

fn normalize_env_entry(
    raw: &str,
    label: &'static str,
    field: &'static str,
) -> Result<String, ConfigError> {
    if raw.is_empty() {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "variable name or pattern cannot be empty",
        });
    }
    if raw.contains('=') || raw.contains('\0') {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "variable name or pattern cannot contain `=` or NUL",
        });
    }
    let (negated, inner) = match raw.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    if inner.is_empty() {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "negated variable name or pattern cannot be empty",
        });
    }
    if inner.starts_with('!') {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "entry cannot start with `!!`",
        });
    }
    if is_internal_control_env(inner.as_bytes()) {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "internal dejatest control variable cannot be configured in `env`",
        });
    }
    let normalized = if inner.contains('*') {
        if inner.bytes().all(|b| b == b'*') {
            return Err(ConfigError::InvalidField {
                label,
                field,
                value: raw.to_string(),
                reason: "pattern cannot be only wildcards (use a prefix/suffix like `APP_*`)",
            });
        }
        collapse_stars(inner)
    } else {
        inner.to_string()
    };
    if negated {
        Ok(format!("!{normalized}"))
    } else {
        Ok(normalized)
    }
}

fn parse_max_age(
    raw: &str,
    label: &'static str,
    field: &'static str,
) -> Result<Duration, ConfigError> {
    let err = |reason: &'static str| ConfigError::InvalidField {
        label,
        field,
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

fn normalize_ignore_pattern(
    raw: &str,
    label: &'static str,
    field: &'static str,
) -> Result<IgnoreRule, ConfigError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ConfigError::InvalidField {
            label,
            field,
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
            field,
            value: raw.to_string(),
            reason: "negated pattern cannot be empty",
        });
    }
    if inner.starts_with('!') {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "pattern cannot start with `!!`",
        });
    }
    if inner.starts_with(':') {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "pattern cannot start with `:`",
        });
    }
    if inner.starts_with('/') || Path::new(inner).is_absolute() {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "pattern must be relative to the repository root",
        });
    }
    let trimmed = inner.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Err(ConfigError::InvalidField {
            label,
            field,
            value: raw.to_string(),
            reason: "pattern cannot target the entire repository root",
        });
    }
    if trimmed.split('/').any(|seg| seg == "..") {
        return Err(ConfigError::InvalidField {
            label,
            field,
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

/// Resolved scope paths plus any external ancestor symlink hops traversed to
/// reach the repository (such as macOS `/var -> /private/var` or a worktree alias).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedScopes {
    pub paths: Vec<PathBuf>,
    pub external_symlinks: Vec<(PathBuf, PathBuf)>,
}

/// Resolve and validate CLI `--scope` paths (relative to `repo.rel_cwd`) or,
/// when no CLI `--scope` was passed, repo-relative `rule_scopes` from matching
/// `[[rules]]` entries.
///
/// Canonicalizes on-disk paths so intermediate symlinks (`link/../input`) and
/// final symlinks (`link -> backend`) always hash the real in-repository target
/// (plus every traversed in-repo symlink and any external ancestor symlink
/// mapping). Validates every scope before collapsing root coverage to an empty
/// `paths` vector.
pub fn resolve_scopes(
    cli_scopes: &[OsString],
    rule_scopes: &[PathBuf],
    repo: &GitRepo,
) -> Result<ResolvedScopes, ConfigError> {
    if cli_scopes.is_empty() && rule_scopes.is_empty() {
        return Ok(ResolvedScopes::default());
    }

    let canonical_wt = fs::canonicalize(&repo.work_tree).map_err(|source| ConfigError::Io {
        path: repo.work_tree.clone(),
        source,
    })?;
    let mut scopes = BTreeSet::new();
    let mut external_symlinks = BTreeSet::new();
    let mut covers_root = false;

    if cli_scopes.is_empty() {
        for rel in rule_scopes {
            let candidate = repo.work_tree.join(rel);
            let label = rel.to_string_lossy().into_owned();
            resolve_scope_candidate(
                &candidate,
                &label,
                ScopeSource::Rule,
                &repo.work_tree,
                &canonical_wt,
                &mut scopes,
                &mut external_symlinks,
                &mut covers_root,
            )?;
        }
    } else {
        for raw in cli_scopes {
            let raw_display = raw.to_string_lossy().into_owned();
            if raw.is_empty() || raw.as_encoded_bytes().contains(&0) {
                return Err(ConfigError::InvalidScope {
                    source: ScopeSource::Cli,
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
            resolve_scope_candidate(
                &candidate,
                &raw_display,
                ScopeSource::Cli,
                &repo.work_tree,
                &canonical_wt,
                &mut scopes,
                &mut external_symlinks,
                &mut covers_root,
            )?;
        }
    }

    Ok(ResolvedScopes {
        paths: if covers_root {
            Vec::new()
        } else {
            scopes.into_iter().collect()
        },
        external_symlinks: external_symlinks.into_iter().collect(),
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_scope_candidate(
    candidate: &Path,
    display_label: &str,
    scope_source: ScopeSource,
    work_tree: &Path,
    canonical_wt: &Path,
    scopes: &mut BTreeSet<PathBuf>,
    external_symlinks: &mut BTreeSet<(PathBuf, PathBuf)>,
    covers_root: &mut bool,
) -> Result<(), ConfigError> {
    if let Ok(rel) = candidate
        .strip_prefix(work_tree)
        .or_else(|_| candidate.strip_prefix(canonical_wt))
        && is_git_internal(rel)
    {
        return Err(ConfigError::InvalidScope {
            source: scope_source,
            raw: display_label.to_string(),
            reason: "cannot scope to `.git`",
        });
    }

    let canonical_target = match fs::canonicalize(candidate) {
        Ok(p) => p,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Err(ConfigError::ScopeNotFound {
                source: scope_source,
                raw: display_label.to_string(),
            });
        }
        Err(source) => {
            return Err(ConfigError::Io {
                path: candidate.to_path_buf(),
                source,
            });
        }
    };

    let resolved_rel = canonical_target
        .strip_prefix(canonical_wt)
        .map(Path::to_path_buf)
        .map_err(|_| ConfigError::ScopeOutsideRepo {
            source: scope_source,
            raw: display_label.to_string(),
        })?;

    if is_git_internal(&resolved_rel) {
        return Err(ConfigError::InvalidScope {
            source: scope_source,
            raw: display_label.to_string(),
            reason: "cannot scope to `.git`",
        });
    }

    // Record every in-repo symlink traversed to reach `candidate`, allow external
    // ancestor aliases of `canonical_wt` (recording their `(link, target)` mapping
    // in the cache key), and reject all other external symlink hops.
    collect_in_repo_symlinks(
        candidate,
        display_label,
        scope_source,
        work_tree,
        canonical_wt,
        scopes,
        external_symlinks,
    )?;

    if resolved_rel.as_os_str().is_empty() {
        *covers_root = true;
        return Ok(());
    }

    scopes.insert(resolved_rel);
    Ok(())
}

enum WalkComp {
    Root(OsString),
    Parent,
    Normal(OsString),
}

fn push_components_front(pending: &mut VecDeque<WalkComp>, path: &Path) {
    let comps: Vec<WalkComp> = path
        .components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            Component::RootDir | Component::Prefix(_) => {
                Some(WalkComp::Root(c.as_os_str().to_os_string()))
            }
            Component::ParentDir => Some(WalkComp::Parent),
            Component::Normal(p) => Some(WalkComp::Normal(p.to_os_string())),
        })
        .collect();
    for comp in comps.into_iter().rev() {
        pending.push_front(comp);
    }
}

fn collect_in_repo_symlinks(
    candidate: &Path,
    display_label: &str,
    scope_source: ScopeSource,
    work_tree: &Path,
    canonical_wt: &Path,
    scopes: &mut BTreeSet<PathBuf>,
    external_symlinks: &mut BTreeSet<(PathBuf, PathBuf)>,
) -> Result<(), ConfigError> {
    let (mut cur, tail) = if let Ok(rel) = candidate.strip_prefix(work_tree) {
        (canonical_wt.to_path_buf(), rel)
    } else if let Ok(rel) = candidate.strip_prefix(canonical_wt) {
        (canonical_wt.to_path_buf(), rel)
    } else {
        (PathBuf::new(), candidate)
    };

    let mut pending = VecDeque::new();
    push_components_front(&mut pending, tail);
    let mut hops = 0usize;

    while let Some(comp) = pending.pop_front() {
        match comp {
            WalkComp::Root(root) => cur = PathBuf::from(root),
            WalkComp::Parent => {
                cur.pop();
            }
            WalkComp::Normal(part) => {
                cur.push(&part);
                if part == ".git"
                    && cur
                        .strip_prefix(canonical_wt)
                        .is_ok_and(|rel| !rel.as_os_str().is_empty())
                {
                    return Err(ConfigError::InvalidScope {
                        source: scope_source,
                        raw: display_label.to_string(),
                        reason: "cannot scope to `.git`",
                    });
                }
                let meta = fs::symlink_metadata(&cur).map_err(|source| ConfigError::Io {
                    path: cur.clone(),
                    source,
                })?;
                if meta.file_type().is_symlink() {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return Err(ConfigError::InvalidScope {
                            source: scope_source,
                            raw: display_label.to_string(),
                            reason: "too many levels of symbolic links",
                        });
                    }
                    let target = fs::read_link(&cur).map_err(|source| ConfigError::Io {
                        path: cur.clone(),
                        source,
                    })?;
                    if let Ok(link_rel) = cur.strip_prefix(canonical_wt) {
                        if !link_rel.as_os_str().is_empty() {
                            scopes.insert(link_rel.to_path_buf());
                        }
                    } else if fs::canonicalize(&cur).is_ok_and(|c| canonical_wt.starts_with(&c)) {
                        external_symlinks.insert((cur.clone(), target.clone()));
                    } else {
                        return Err(ConfigError::ScopeOutsideRepo {
                            source: scope_source,
                            raw: display_label.to_string(),
                        });
                    }
                    if target.is_absolute() {
                        cur = PathBuf::new();
                    } else {
                        cur.pop();
                    }
                    push_components_front(&mut pending, &target);
                }
            }
        }
    }
    Ok(())
}

fn is_git_internal(rel: &Path) -> bool {
    rel.components()
        .any(|c| c == Component::Normal(std::ffi::OsStr::new(".git")))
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

    fn os_vec(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn config_parsing_validation_and_extra_file_hashing() {
        let tmp = TempDir::new("parse");

        // Missing config file yields empty default with no digest.
        let empty = RepoConfig::load(&tmp.0).unwrap();
        assert_eq!(empty, LoadedConfig::default());

        // Valid config deduplicates, normalizes, and sorts fields, including `[remote]` and `[[rules]]`.
        fs::write(
            tmp.0.join(CONFIG_FILE_NAME),
            r#"
env = ["REDIS_URL", "DB_URL", "DB_URL", "DATASETS_**", "!DATASETS_LOCK", "!APP_**_TMP"]
files = ["./.env", "sub/local.env", ".env"]
ignore = ["./docs/", "**/*.md", "docs/"]
max_age = "24h"

[remote]
url = "s3://team-cache/my-repo/"
endpoint = "https://acct.r2.cloudflarestorage.com/"
region = "auto"
mode = "read"
tag = "ubuntu-24.04"

[[rules]]
command = ["./scripts/e2e**"]
cache = false

[[rules]]
cwd = "./services/api/"
ignore = ["services/worker/"]
files = ["services/api/.env"]
scope = ["./services/api/", "."]
max_age = "2h"
remote = false
"#,
        )
        .unwrap();
        let loaded = RepoConfig::load(&tmp.0).unwrap();
        assert!(loaded.digests.repo.is_some());
        assert!(loaded.digests.local.is_none());
        assert_eq!(loaded.config.remote.bucket.as_deref(), Some("team-cache"));
        assert_eq!(loaded.config.remote.prefix, "my-repo");
        assert_eq!(
            loaded.config.remote.endpoint.as_deref(),
            Some("https://acct.r2.cloudflarestorage.com")
        );
        assert_eq!(loaded.config.remote.region.as_deref(), Some("auto"));
        assert_eq!(
            loaded.config.remote.mode,
            Some(crate::remote::RemoteMode::Read)
        );
        assert_eq!(loaded.config.remote.tag.as_deref(), Some("ubuntu-24.04"));
        assert_eq!(
            loaded.config.env,
            vec![
                "!APP_*_TMP",
                "!DATASETS_LOCK",
                "DATASETS_*",
                "DB_URL",
                "REDIS_URL",
            ]
        );
        assert_eq!(
            loaded.config.env_patterns(),
            vec!["!APP_*_TMP", "!DATASETS_LOCK", "DATASETS_*"]
        );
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
        assert_eq!(loaded.config.rules.len(), 2);
        assert_eq!(
            loaded.config.rules[0].command,
            Some(vec!["scripts/e2e*".to_string()])
        );
        assert_eq!(loaded.config.rules[0].cache, Some(false));
        assert_eq!(
            loaded.config.rules[1].cwd,
            Some(PathBuf::from("services/api"))
        );
        assert_eq!(
            loaded.config.rules[1].scope,
            vec![PathBuf::from("."), PathBuf::from("services/api")]
        );
        assert_eq!(loaded.config.rules[1].remote, Some(false));

        assert_local_merge_and_rules_resolution(&tmp.0);
        assert_invalid_configs(&tmp.0);
        assert_extra_file_hashing(&tmp.0);
    }

    fn assert_local_merge_and_rules_resolution(root: &Path) {
        let common_dir = root.join(".git");
        fs::create_dir_all(common_dir.join("dejatest")).unwrap();
        fs::write(
            common_dir.join(LOCAL_CONFIG_REL_PATH),
            r#"
env = ["API_KEY", "DB_URL"]
files = [".env.local"]
ignore = ["notes/", "./!literal/", "!./docs/fixtures/"]
max_age = "30m"

[remote]
mode = "read-write"

[[rules]]
cwd = "services/api"
command = ["uv", "run", "pytest"]
env = ["UV_*"]
max_age = "10m"
"#,
        )
        .unwrap();
        let merged = RepoConfig::load_for_repo(root, &common_dir).unwrap();
        assert!(merged.digests.repo.is_some());
        assert!(merged.digests.local.is_some());
        assert_eq!(
            merged.config.remote.mode,
            Some(crate::remote::RemoteMode::ReadWrite)
        );
        assert_eq!(merged.config.remote.bucket.as_deref(), Some("team-cache"));
        assert_eq!(
            merged.config.max_age,
            Some(Duration::from_secs(30 * 60)),
            "shorter max_age must win on merge"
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
        assert_eq!(merged.config.rules.len(), 3);

        // Resolving inside `services/api/tests/` matches both cwd-only and cwd+command rules.
        let eff = merged
            .config
            .resolve_for_run(
                Path::new("services/api/tests/"),
                &os_vec(&["uv", "run", "pytest", "-q"]),
                false,
            )
            .unwrap();
        assert!(!eff.is_cache_disabled());
        assert!(eff.is_remote_disabled());
        assert_eq!(eff.remote_disabled_by, vec!["cwd=services/api".to_string()]);
        assert_eq!(eff.max_age, Some(Duration::from_secs(10 * 60)));
        assert!(eff.env.contains(&"UV_*".to_string()));
        assert!(eff.files.contains(&PathBuf::from("services/api/.env")));
        assert!(
            eff.ignore
                .contains(&IgnoreRule::exclude("services/worker/**"))
        );
        assert_eq!(
            eff.matched_rules,
            vec![
                "cwd=services/api".to_string(),
                "cwd=services/api command=uv run pytest".to_string(),
            ]
        );

        // `services/api-extra/` must NOT match `cwd = "services/api"`.
        let other = merged
            .config
            .resolve_for_run(
                Path::new("services/api-extra/"),
                &os_vec(&["uv", "run", "pytest"]),
                false,
            )
            .unwrap();
        assert_eq!(other.matched_rules, Vec::<String>::new());

        // `./scripts/e2e.sh` and `.//scripts/e2e.sh` match `command = ["./scripts/e2e**"]`.
        let disabled = merged
            .config
            .resolve_for_run(
                Path::new(""),
                &os_vec(&[".//scripts/e2e.sh", "--fast"]),
                false,
            )
            .unwrap();
        assert!(disabled.is_cache_disabled());
        assert_eq!(
            disabled.cache_disabled_by,
            vec!["command=scripts/e2e*".to_string()]
        );

        assert_rule_matching_and_cap_precedence();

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
    }

    fn assert_rule_matching_and_cap_precedence() {
        let parsed: RawRepoConfig = toml::from_str(
            r#"
env = ["APP_*", "!APP_LOCK"]

[[rules]]
command = ["/bin/cat"]
ignore = ["secret/"]

[[rules]]
command = ["./*"]
ignore = ["other/"]

[[rules]]
command = ["./test"]
ignore = ["tests/"]

[[rules]]
command = ["test"]
ignore = ["bare_test/"]

[[rules]]
command = ["./bin/cat"]
ignore = ["rel_bin/"]

[[rules]]
command = ["sh"]
env = ["APP_LOCK"]
"#,
        )
        .unwrap();
        let cfg = validate_raw_config(parsed, CONFIG_FILE_NAME).unwrap();

        // `.//bin/cat` and `bin//cat` are relative paths: match `./*` and `./bin/cat`, NEVER `/bin/cat`.
        for prog in [".//bin/cat", "bin//cat"] {
            let rel_cat = cfg
                .resolve_for_run(Path::new(""), &os_vec(&[prog, "a"]), false)
                .unwrap();
            assert_eq!(
                rel_cat.matched_rules,
                vec!["command=./*".to_string(), "command=bin/cat".to_string()],
                "prog={prog}"
            );
        }

        // Bare `cat` and `/bin/cat` never match `./*`; bare `test` matches `test` (not `./test`),
        // and `.//test` matches `./test` (never bare `test`).
        let bare_cat = cfg
            .resolve_for_run(Path::new(""), &os_vec(&["cat", "a"]), false)
            .unwrap();
        assert_eq!(bare_cat.matched_rules, Vec::<String>::new());
        let abs_cat = cfg
            .resolve_for_run(Path::new(""), &os_vec(&["/bin/cat", "a"]), false)
            .unwrap();
        assert_eq!(abs_cat.matched_rules, vec!["command=/bin/cat".to_string()]);
        let bare_test = cfg
            .resolve_for_run(Path::new(""), &os_vec(&["test", "-f", "a"]), false)
            .unwrap();
        assert_eq!(bare_test.matched_rules, vec!["command=test".to_string()]);
        let local_test = cfg
            .resolve_for_run(Path::new(""), &os_vec(&[".//test"]), false)
            .unwrap();
        assert_eq!(
            local_test.matched_rules,
            vec!["command=./*".to_string(), "command=./test".to_string()]
        );

        // Rule exact positive `APP_LOCK` is recorded in `rule_env_exact` to beat global `!APP_LOCK`.
        let sh_eff = cfg
            .resolve_for_run(Path::new(""), &os_vec(&["sh", "-c", "true"]), false)
            .unwrap();
        assert_eq!(sh_eff.rule_env_exact, vec!["APP_LOCK".to_string()]);

        // Effective merged scope cap (257 paths) fails without override, succeeds with CLI `--scope`
        // override, and succeeds when another matching rule sets `cache = false`.
        let mk_scopes = |prefix: &str, n: usize| {
            (0..n)
                .map(|i| PathBuf::from(format!("{prefix}_{i}")))
                .collect()
        };
        let mut big = RepoConfig {
            rules: vec![
                ConfigRule {
                    command: Some(vec!["pytest".into()]),
                    scope: mk_scopes("a", 200),
                    ..ConfigRule::default()
                },
                ConfigRule {
                    command: Some(vec!["pytest".into()]),
                    scope: mk_scopes("b", 100),
                    ..ConfigRule::default()
                },
            ],
            ..RepoConfig::default()
        };
        assert!(
            big.resolve_for_run(Path::new(""), &os_vec(&["pytest"]), false)
                .is_err()
        );
        assert!(
            big.resolve_for_run(Path::new(""), &os_vec(&["pytest"]), true)
                .is_ok()
        );
        big.rules.push(ConfigRule {
            command: Some(vec!["pytest".into()]),
            cache: Some(false),
            ..ConfigRule::default()
        });
        let disabled = big
            .resolve_for_run(Path::new(""), &os_vec(&["pytest"]), false)
            .unwrap();
        assert!(disabled.is_cache_disabled());
    }

    fn assert_invalid_configs(root: &Path) {
        let bad_configs = [
            ("unknown field", r#"envs = ["FOO"]"#),
            (
                "legacy scopes table rejected",
                "[scopes]\nfoo = [\"lib\"]\n",
            ),
            ("empty env", r#"env = [""]"#),
            ("env with equals", r#"env = ["A=B"]"#),
            ("wildcard-only env", r#"env = ["*"]"#),
            ("double-wildcard-only env", r#"env = ["**"]"#),
            ("bare bang env", r#"env = ["!"]"#),
            ("double bang env", r#"env = ["!!FOO"]"#),
            ("negated wildcard-only env", r#"env = ["!*"]"#),
            ("internal control env", r#"env = ["DEJATEST_VERBOSE"]"#),
            (
                "negated internal control env",
                r#"env = ["!DEJATEST_VERBOSE"]"#,
            ),
            (
                "internal remote secret env",
                r#"env = ["DEJATEST_S3_SECRET_ACCESS_KEY"]"#,
            ),
            (
                "internal remote signing env",
                r#"env = ["DEJATEST_REMOTE_SIGNING_KEY"]"#,
            ),
            (
                "remote secret in toml rejected",
                "[remote]\nurl = \"s3://my-bucket\"\nsecret_access_key = \"nope\"\n",
            ),
            (
                "remote http non-loopback rejected",
                "[remote]\nurl = \"s3://my-bucket\"\nendpoint = \"http://r2.example.com\"\n",
            ),
            (
                "remote bad mode rejected",
                "[remote]\nurl = \"s3://my-bucket\"\nmode = \"write\"\n",
            ),
            (
                "remote bad url scheme rejected",
                "[remote]\nurl = \"https://my-bucket\"\n",
            ),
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
            ("rule missing matcher", "[[rules]]\nignore = [\"docs/\"]\n"),
            ("rule unknown field", "[[rules]]\ncwd = \"a\"\nbogus = 1\n"),
            ("rule dot cwd", "[[rules]]\ncwd = \".\"\n"),
            ("rule dot-slash cwd", "[[rules]]\ncwd = \"./\"\n"),
            ("rule glob cwd", "[[rules]]\ncwd = \"services/*\"\n"),
            ("rule escaping cwd", "[[rules]]\ncwd = \"../out\"\n"),
            ("rule git cwd", "[[rules]]\ncwd = \".git/hooks\"\n"),
            ("rule empty command", "[[rules]]\ncommand = []\n"),
            ("rule empty program", "[[rules]]\ncommand = [\"\"]\n"),
            ("rule dot-slash program", "[[rules]]\ncommand = [\"./\"]\n"),
            (
                "rule double-slash program",
                "[[rules]]\ncommand = [\".//\"]\n",
            ),
            ("rule empty scope", "[[rules]]\ncwd = \"a\"\nscope = []\n"),
            (
                "rule escaping scope",
                "[[rules]]\ncwd = \"a\"\nscope = [\"../outside\"]\n",
            ),
            (
                "rule git scope",
                "[[rules]]\ncwd = \"a\"\nscope = [\"nested/.git/HEAD\"]\n",
            ),
        ];
        for (label, content) in bad_configs {
            fs::write(root.join(CONFIG_FILE_NAME), content).unwrap();
            assert!(
                RepoConfig::load(root).is_err(),
                "expected config rejection for: {label}"
            );
        }

        // Rejected secrets in TOML or endpoint URLs must never appear in error text.
        for (case, content, needle) in [
            (
                "forbidden secret field",
                "[remote]\nurl = \"s3://my-bucket\"\nsecret_access_key = \"SUPERSECRET_VAL\"\n",
                "SUPERSECRET_VAL",
            ),
            (
                "endpoint with userinfo",
                "[remote]\nurl = \"s3://my-bucket\"\nendpoint = \"https://user:HUNTER2@r2.example.com\"\n",
                "HUNTER2",
            ),
            (
                "type mismatch on remote table",
                "remote = \"s3://user:HUNTER2@bucket\"\n",
                "HUNTER2",
            ),
            (
                "type mismatch on rule remote bool",
                "[[rules]]\ncwd = \"a\"\nremote = \"SUPERSECRET_VAL\"\n",
                "SUPERSECRET_VAL",
            ),
            (
                "type mismatch numeric scalar",
                "[remote]\nmode = 1234567890\n",
                "1234567890",
            ),
            (
                "unterminated string syntax error",
                "remote = \"SECRET_SYNTAX",
                "SECRET_SYNTAX",
            ),
        ] {
            fs::write(root.join(CONFIG_FILE_NAME), content).unwrap();
            let err_text = RepoConfig::load(root).unwrap_err().to_string();
            assert!(
                !err_text.contains(needle),
                "config error for `{case}` must not echo `{needle}`: {err_text}"
            );
        }
    }

    fn assert_extra_file_hashing(root: &Path) {
        let files = vec![PathBuf::from(".env")];
        let snap_absent = hash_extra_files(root, &files).unwrap();
        let h_absent = snap_absent.digest.unwrap();
        assert_eq!(snap_absent.missing, vec![PathBuf::from(".env")]);
        fs::write(root.join(".env"), "A=1\n").unwrap();
        let snap_v1 = hash_extra_files(root, &files).unwrap();
        let h_v1 = snap_v1.digest.unwrap();
        assert_eq!(snap_v1.missing, Vec::<PathBuf>::new());
        fs::write(root.join(".env"), "A=2\n").unwrap();
        let h_v2 = hash_extra_files(root, &files).unwrap().digest.unwrap();
        assert_ne!(h_absent, h_v1);
        assert_ne!(h_v1, h_v2);

        let snap_not_dir = hash_extra_files(root, &[PathBuf::from(".env/child")]).unwrap();
        assert!(snap_not_dir.digest.is_some());
        assert_eq!(snap_not_dir.missing, vec![PathBuf::from(".env/child")]);

        fs::create_dir(root.join("dir_entry")).unwrap();
        assert!(matches!(
            hash_extra_files(root, &[PathBuf::from("dir_entry")]),
            Err(ConfigError::NotARegularFile { .. })
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::set_permissions(root.join(".env"), fs::Permissions::from_mode(0o644)).unwrap();
            let h_noexec = hash_extra_files(root, &files).unwrap().digest.unwrap();
            fs::set_permissions(root.join(".env"), fs::Permissions::from_mode(0o755)).unwrap();
            let h_exec = hash_extra_files(root, &files).unwrap().digest.unwrap();
            assert_ne!(
                h_noexec, h_exec,
                "execute permission must change extra file hash"
            );

            fs::remove_file(root.join(".env")).unwrap();
            symlink(root.join("missing-target"), root.join(".env")).unwrap();
            let snap_dangling = hash_extra_files(root, &files).unwrap();
            let h_dangling = snap_dangling.digest.unwrap();
            assert_eq!(snap_dangling.missing, vec![PathBuf::from(".env")]);
            assert_ne!(h_dangling, h_absent);

            fs::write(root.join("missing-target"), "A=1\n").unwrap();
            let snap_symlink = hash_extra_files(root, &files).unwrap();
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

        // Relative CLI scopes resolve against rel_cwd, deduplicate, and sort.
        let resolved = resolve_scopes(
            &[
                OsString::from("."),
                OsString::from("../../libs/shared"),
                OsString::from("./"),
            ],
            &[],
            &repo,
        )
        .unwrap();
        assert_eq!(
            resolved.paths,
            vec![PathBuf::from("libs/shared"), PathBuf::from("services/auth")]
        );

        // Rule scopes resolve relative to repo root even from a subdirectory,
        // and explicit CLI `--scope` overrides rule scopes.
        let rule_scopes = vec![PathBuf::from("libs/shared"), PathBuf::from("base/input")];
        assert_eq!(
            resolve_scopes(&[], &rule_scopes, &repo).unwrap().paths,
            vec![PathBuf::from("base/input"), PathBuf::from("libs/shared")]
        );
        assert_eq!(
            resolve_scopes(&[OsString::from(".")], &rule_scopes, &repo)
                .unwrap()
                .paths,
            vec![PathBuf::from("services/auth")]
        );
        assert_eq!(
            resolve_scopes(&[], &[PathBuf::from(".")], &repo)
                .unwrap()
                .paths,
            Vec::<PathBuf>::new()
        );

        // Resolving to repo root collapses to full repo, but still validates later args.
        assert_eq!(
            resolve_scopes(&[OsString::from("../..")], &[], &repo)
                .unwrap()
                .paths,
            Vec::<PathBuf>::new()
        );
        assert!(matches!(
            resolve_scopes(
                &[OsString::from("../.."), OsString::from("../../..")],
                &[],
                &repo
            ),
            Err(ConfigError::ScopeOutsideRepo { .. })
        ));

        // Escaping repo root, missing paths, and `.git` (top-level or nested) are rejected.
        fs::create_dir_all(tmp.0.join("nested/.git")).unwrap();
        fs::write(tmp.0.join("nested/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        for (raw, check) in [
            ("../../..", "outside"),
            ("nonexistent", "missing"),
            ("../../.git", "invalid"),
            ("../../nested/.git/HEAD", "invalid"),
        ] {
            let err = resolve_scopes(&[OsString::from(raw)], &[], &repo).unwrap_err();
            match check {
                "outside" => assert!(matches!(err, ConfigError::ScopeOutsideRepo { .. })),
                "missing" => assert!(matches!(err, ConfigError::ScopeNotFound { .. })),
                _ => assert!(matches!(err, ConfigError::InvalidScope { .. })),
            }
        }

        // Missing rule scope reports `rule `scope`` rather than `--scope`.
        let rule_err = resolve_scopes(&[], &[PathBuf::from("missing_rule_path")], &repo)
            .unwrap_err()
            .to_string();
        assert!(
            rule_err.contains("invalid rule `scope` `missing_rule_path`")
                && !rule_err.contains("--scope"),
            "{rule_err}"
        );

        assert_dotgit_worktree_scopes(&tmp.0);

        #[cfg(unix)]
        assert_scope_symlink_rules(&tmp.0, repo);
    }

    fn assert_dotgit_worktree_scopes(root: &Path) {
        let dotgit_wt = root.join(".git/wts/x");
        fs::create_dir_all(dotgit_wt.join("pkg")).unwrap();
        let dotgit_repo = GitRepo {
            work_tree: dotgit_wt,
            git_dir: root.join(".git/worktrees/x"),
            common_dir: root.join(".git"),
            index_path: root.join(".git/worktrees/x/index"),
            rel_cwd: PathBuf::new(),
        };
        assert_eq!(
            resolve_scopes(&[OsString::from("pkg")], &[], &dotgit_repo)
                .unwrap()
                .paths,
            vec![PathBuf::from("pkg")]
        );
    }

    #[cfg(unix)]
    fn assert_scope_symlink_rules(root: &Path, repo: GitRepo) {
        use std::os::unix::fs::symlink;
        let root_repo = GitRepo {
            rel_cwd: PathBuf::new(),
            ..repo
        };
        symlink(root.join("base/dir"), root.join("link")).unwrap();
        // `link/../input` resolves through symlink to `base/input` and records intermediate `link`.
        assert_eq!(
            resolve_scopes(&[OsString::from("link/../input")], &[], &root_repo)
                .unwrap()
                .paths,
            vec![PathBuf::from("base/input"), PathBuf::from("link")]
        );
        // Direct symlink scope includes both the resolved target and the link itself.
        assert_eq!(
            resolve_scopes(&[OsString::from("link")], &[], &root_repo)
                .unwrap()
                .paths,
            vec![PathBuf::from("base/dir"), PathBuf::from("link")]
        );
        // Nested symlink inside a symlink target (`active -> cur/sub`, `cur -> base`) records
        // BOTH `active` and `cur` alongside the resolved file.
        fs::create_dir_all(root.join("base/dir/sub")).unwrap();
        fs::write(root.join("base/dir/sub/f"), "ok\n").unwrap();
        symlink("base/dir", root.join("cur")).unwrap();
        symlink("cur/sub", root.join("active")).unwrap();
        assert_eq!(
            resolve_scopes(&[], &[PathBuf::from("active/f")], &root_repo)
                .unwrap()
                .paths,
            vec![
                PathBuf::from("active"),
                PathBuf::from("base/dir/sub/f"),
                PathBuf::from("cur"),
            ]
        );
        // A symlink chain that escapes the repository to an external symlink and
        // returns back into the repository must be rejected so external retargeting
        // cannot produce silent stale hits.
        let ext_dir = TempDir::new("ext-link");
        symlink(root.join("base/input"), ext_dir.0.join("bounce")).unwrap();
        symlink(ext_dir.0.join("bounce"), root.join("esc_link")).unwrap();
        assert!(matches!(
            resolve_scopes(&[], &[PathBuf::from("esc_link")], &root_repo),
            Err(ConfigError::ScopeOutsideRepo {
                source: ScopeSource::Rule,
                ..
            })
        ));
        assert!(matches!(
            resolve_scopes(
                &[ext_dir.0.join("bounce").into_os_string()],
                &[],
                &root_repo
            ),
            Err(ConfigError::ScopeOutsideRepo {
                source: ScopeSource::Cli,
                ..
            })
        ));

        assert_symlinked_parent_and_ancestor_alias();
    }

    #[cfg(unix)]
    fn assert_symlinked_parent_and_ancestor_alias() {
        use std::os::unix::fs::symlink;
        // Repository behind a symlinked parent (macOS `/var -> /private/var` layout)
        // accepts in-repo absolute symlink targets AND records external ancestor hops
        // so retargeting an ancestor alias (`alias -> base` vs `alias -> base/r`)
        // changes the cache key.
        let parent = TempDir::new("sym-parent");
        let real_repo = parent.0.join("base/r/r");
        fs::create_dir_all(real_repo.join("r")).unwrap();
        fs::create_dir_all(real_repo.join(".git")).unwrap();
        fs::write(real_repo.join("f"), "root-f\n").unwrap();
        fs::write(real_repo.join("r/f"), "nested-f\n").unwrap();

        let alias = parent.0.join("alias");
        symlink(parent.0.join("base"), &alias).unwrap();
        symlink(alias.join("r/r/f"), real_repo.join("via_alias")).unwrap();

        let sym_repo = GitRepo {
            work_tree: alias.join("r/r"),
            git_dir: real_repo.join(".git"),
            common_dir: real_repo.join(".git"),
            index_path: real_repo.join(".git/index"),
            rel_cwd: PathBuf::new(),
        };
        let r1 = resolve_scopes(&[OsString::from("via_alias")], &[], &sym_repo).unwrap();
        assert_eq!(
            r1.paths,
            vec![PathBuf::from("f"), PathBuf::from("via_alias")]
        );
        assert_ne!(r1.external_symlinks, Vec::new());

        // Retarget `alias` from `base` to `base/r` (still an ancestor of `base/r/r`?
        // Actually `base/r` is an ancestor of `base/r/r`! `via_alias` now points to `base/r/r/r/f`).
        fs::remove_file(&alias).unwrap();
        symlink(parent.0.join("base/r"), &alias).unwrap();
        let real_wt_repo = GitRepo {
            work_tree: real_repo.clone(),
            ..sym_repo
        };
        let r2 = resolve_scopes(&[OsString::from("via_alias")], &[], &real_wt_repo).unwrap();
        assert_ne!(
            r1.external_symlinks, r2.external_symlinks,
            "retargeting an external ancestor symlink must change external_symlinks"
        );
    }
}
