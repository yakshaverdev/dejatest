use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::IgnoreRule;

static TEMP_INDEX_COUNTER: AtomicU64 = AtomicU64::new(0);

const GIT_REPO_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

const GIT_PATHSPEC_ENV_VARS: &[&str] = &[
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

/// Summary of paths differing between two git trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeDiffSummary {
    pub paths: Vec<String>,
    pub extra: usize,
    pub includes_config: bool,
}

/// Tree hash plus optional diagnostic warnings (such as `ignore` patterns that
/// matched zero files in an unscoped working tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeHashReport {
    pub hash: TreeHash,
    pub unmatched_ignores: Vec<String>,
    pub ignore_checks_capped: bool,
}

const MAX_UNMATCHED_IGNORE_CHECKS: usize = 32;

/// Replace ASCII/Unicode control and bidirectional override characters so
/// arbitrary filenames or error messages are safe on a single stderr line.
#[must_use]
pub(crate) fn sanitize_terminal_text(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else if c.is_control()
                || matches!(
                    c,
                    '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}'
                )
            {
                '?'
            } else {
                c
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TreeHash(String);

impl TreeHash {
    pub fn parse(raw: impl Into<String>) -> Option<Self> {
        let s = raw.into();
        if matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(Self(s))
        } else {
            None
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn short(&self) -> &str {
        let len = self.0.len().min(7);
        &self.0[..len]
    }

    #[must_use]
    pub fn is_empty_tree(&self) -> bool {
        self.0 == EMPTY_TREE_SHA1 || self.0 == EMPTY_TREE_SHA256
    }
}

impl fmt::Display for TreeHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepo {
    pub work_tree: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub index_path: PathBuf,
    pub rel_cwd: PathBuf,
}

#[derive(Debug)]
pub enum GitError {
    NotAGitRepo,
    NotInsideWorkTree,
    SparseCheckoutUnsupported,
    EmptyFilteredTree,
    Spawn {
        command: &'static str,
        source: io::Error,
    },
    CommandFailed {
        command: &'static str,
        stderr: String,
    },
    InvalidOutput {
        command: &'static str,
        detail: String,
    },
    Io {
        context: &'static str,
        source: io::Error,
    },
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAGitRepo => f.write_str("not inside a git repository"),
            Self::NotInsideWorkTree => f.write_str("not inside a git working tree"),
            Self::SparseCheckoutUnsupported => {
                f.write_str("sparse-checkout worktrees are not supported for caching")
            }
            Self::EmptyFilteredTree => {
                f.write_str("filtered tree is empty; check --scope and config ignore rules")
            }
            Self::Spawn { command, source } => {
                write!(f, "failed to spawn `{command}`: {source}")
            }
            Self::CommandFailed { command, stderr } => {
                let msg = stderr.trim();
                if msg.is_empty() {
                    write!(f, "`{command}` failed")
                } else {
                    write!(f, "`{command}` failed: {msg}")
                }
            }
            Self::InvalidOutput { command, detail } => {
                write!(f, "unexpected output from `{command}`: {detail}")
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for GitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io { source, .. } => Some(source),
            Self::NotAGitRepo
            | Self::NotInsideWorkTree
            | Self::SparseCheckoutUnsupported
            | Self::EmptyFilteredTree
            | Self::CommandFailed { .. }
            | Self::InvalidOutput { .. } => None,
        }
    }
}

struct TempIndexDirGuard {
    dir: PathBuf,
}

impl Drop for TempIndexDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl GitRepo {
    /// Discover the shared git common directory for `cwd` (works even in bare
    /// or sparse repositories, for read-only commands like `dejatest stats`).
    pub fn discover_common_dir(cwd: &Path) -> Result<PathBuf, GitError> {
        let abs_cwd = if cwd.is_absolute() {
            cwd.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|source| GitError::Io {
                    context: "failed to determine current directory",
                    source,
                })?
                .join(cwd)
        };

        let mut cmd = Command::new("git");
        for var in GIT_REPO_ENV_VARS {
            cmd.env_remove(var);
        }
        let output = cmd
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(&abs_cwd)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .map_err(|source| GitError::Spawn {
                command: "git rev-parse",
                source,
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("not a git repository") {
                return Err(GitError::NotAGitRepo);
            }
            return Err(GitError::CommandFailed {
                command: "git rev-parse",
                stderr: stderr.into_owned(),
            });
        }

        let lines = split_git_lines(&output.stdout);
        if lines.len() != 1 || lines[0].is_empty() {
            return Err(GitError::InvalidOutput {
                command: "git rev-parse",
                detail: format!("expected 1 line, got {}", lines.len()),
            });
        }
        bytes_to_path(lines[0])
    }

    pub fn discover(cwd: &Path) -> Result<Self, GitError> {
        let abs_cwd = if cwd.is_absolute() {
            cwd.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|source| GitError::Io {
                    context: "failed to determine current directory",
                    source,
                })?
                .join(cwd)
        };

        let mut cmd = Command::new("git");
        // Strip inherited GIT_* vars so hooks in linked worktrees (which set
        // GIT_DIR without GIT_WORK_TREE) still discover the real worktree root.
        for var in GIT_REPO_ENV_VARS {
            cmd.env_remove(var);
        }
        let output = cmd
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--is-inside-work-tree",
                "--show-toplevel",
                "--git-common-dir",
                "--git-dir",
                "--git-path",
                "index",
                "--show-prefix",
            ])
            .current_dir(&abs_cwd)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .map_err(|source| GitError::Spawn {
                command: "git rev-parse",
                source,
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("not a git repository") {
                return Err(GitError::NotAGitRepo);
            }
            if stderr.contains("must be run in a work tree") {
                return Err(GitError::NotInsideWorkTree);
            }
            return Err(GitError::CommandFailed {
                command: "git rev-parse",
                stderr: stderr.into_owned(),
            });
        }

        let lines = split_git_lines(&output.stdout);
        if lines.len() != 6 {
            return Err(GitError::InvalidOutput {
                command: "git rev-parse",
                detail: format!("expected 6 lines, got {}", lines.len()),
            });
        }

        if lines[0] != b"true" {
            return Err(GitError::NotInsideWorkTree);
        }

        let work_tree = bytes_to_path(lines[1])?;
        let common_dir = bytes_to_path(lines[2])?;
        let git_dir = bytes_to_path(lines[3])?;
        let index_path = bytes_to_path(lines[4])?;
        let rel_cwd = bytes_to_path(lines[5])?;

        let repo = Self {
            work_tree,
            git_dir,
            common_dir,
            index_path,
            rel_cwd,
        };

        if repo.is_sparse_checkout()? {
            return Err(GitError::SparseCheckoutUnsupported);
        }

        Ok(repo)
    }

    pub fn tree_hash(&self) -> Result<TreeHash, GitError> {
        self.tree_hash_filtered(&[], &[])
    }

    /// Hash the working tree, optionally restricting to `scopes` (worktree-relative
    /// literal paths) and excluding `ignores` (worktree-relative git glob rules).
    pub fn tree_hash_filtered(
        &self,
        scopes: &[PathBuf],
        ignores: &[IgnoreRule],
    ) -> Result<TreeHash, GitError> {
        self.tree_hash_filtered_with_diagnostics(scopes, ignores, false)
            .map(|r| r.hash)
    }

    /// Hash the working tree and, when `check_unmatched_ignores` is true on an
    /// unscoped tree, also report any `ignore` patterns that matched zero files.
    pub fn tree_hash_filtered_with_diagnostics(
        &self,
        scopes: &[PathBuf],
        ignores: &[IgnoreRule],
        check_unmatched_ignores: bool,
    ) -> Result<TreeHashReport, GitError> {
        let temp_dir = create_unique_temp_dir(&self.git_dir)?;
        let _guard = TempIndexDirGuard {
            dir: temp_dir.clone(),
        };
        let temp_index = temp_dir.join("index");

        // Seed the temp index from the real index so `git add -A` reuses git's
        // stat cache, preserving mtime so git's racy-clean check stays intact.
        // If any entry carries `assume-unchanged` or `skip-worktree`, clear those
        // flags in place (preserving tracked force-added entries and index mtime).
        let orig_mtime = copy_index_preserving_mtime(&self.index_path, &temp_index)?;
        if temp_index.exists() {
            self.clear_hidden_index_flags(&temp_index, orig_mtime)?;
        }

        // Run `git add -A` *before* pruning out-of-scope/ignored index entries so
        // the seeded index's preserved mtime stays intact for git's racy-clean check.
        // We scope `git add -A` only by literal `scopes` (never `:(exclude)` on
        // `ignores`) so tracked and untracked files follow identical glob matching
        // rules and `.gitignore` paths in `ignore` never trigger git errors.
        let mut add_cmd = self.git_with_temp_index(&temp_index);
        add_cmd.args(["add", "-A"]);
        if !scopes.is_empty() {
            add_cmd.arg("--");
            for scope in scopes {
                add_cmd.arg(pathspec_with_prefix(":(top,literal)", scope));
            }
        }
        let add_out = add_cmd.output().map_err(|source| GitError::Spawn {
            command: "git add -A",
            source,
        })?;

        if !add_out.status.success() {
            return Err(GitError::CommandFailed {
                command: "git add -A",
                stderr: String::from_utf8_lossy(&add_out.stderr).into_owned(),
            });
        }

        // Strip any seeded index entries outside `scopes` or matching `ignores`
        // using `ls-files | update-index --force-remove` so partially staged files
        // and submodules in the real index never fail interactive `git rm` checks.
        if !scopes.is_empty() {
            let mut pathspecs: Vec<OsString> = Vec::with_capacity(scopes.len() + 1);
            pathspecs.push(OsString::from("."));
            for scope in scopes {
                pathspecs.push(pathspec_with_prefix(":(top,exclude,literal)", scope));
            }
            self.remove_matching_from_index(&temp_index, &pathspecs)?;
        }

        let has_active_ignore = ignores.iter().any(|r| !r.negated);
        let (unmatched_ignores, ignore_checks_capped) = if has_active_ignore {
            self.apply_ignore_rules(
                &temp_index,
                ignores,
                check_unmatched_ignores && scopes.is_empty(),
            )?
        } else {
            (Vec::new(), false)
        };

        let tree_out = self
            .git_with_temp_index(&temp_index)
            .arg("write-tree")
            .output()
            .map_err(|source| GitError::Spawn {
                command: "git write-tree",
                source,
            })?;

        if !tree_out.status.success() {
            return Err(GitError::CommandFailed {
                command: "git write-tree",
                stderr: String::from_utf8_lossy(&tree_out.stderr).into_owned(),
            });
        }

        let raw_hash = String::from_utf8(tree_out.stdout)
            .map_err(|err| GitError::InvalidOutput {
                command: "git write-tree",
                detail: err.to_string(),
            })?
            .trim()
            .to_string();

        let hash = TreeHash::parse(raw_hash.clone()).ok_or_else(|| GitError::InvalidOutput {
            command: "git write-tree",
            detail: format!("invalid tree hash `{raw_hash}`"),
        })?;

        if (!scopes.is_empty() || has_active_ignore) && hash.is_empty_tree() {
            return Err(GitError::EmptyFilteredTree);
        }

        Ok(TreeHashReport {
            hash,
            unmatched_ignores,
            ignore_checks_capped,
        })
    }

    fn apply_ignore_rules(
        &self,
        temp_index: &Path,
        ignores: &[IgnoreRule],
        check_unmatched: bool,
    ) -> Result<(Vec<String>, bool), GitError> {
        let mut pos_rules: Vec<&IgnoreRule> = Vec::new();
        let mut neg_rules: Vec<&IgnoreRule> = Vec::new();
        for ig in ignores {
            if ig.negated {
                neg_rules.push(ig);
            } else {
                pos_rules.push(ig);
            }
        }
        let positives: Vec<OsString> = pos_rules
            .iter()
            .map(|ig| OsString::from(format!(":(top,glob){}", ig.pattern)))
            .collect();
        // Resolve positive ignores and `!` exceptions in separate `ls-files` calls
        // so git's common-prefix optimization never misapplies wildcard exceptions
        // like `ignore = ["docs/", "!**/keep.md"]`.
        let mut to_remove = self.ls_matching_in_index(temp_index, &positives)?;
        let had_positive_matches = !to_remove.is_empty();
        let mut unmatched = Vec::new();
        let mut capped = false;

        if check_unmatched {
            if !had_positive_matches {
                for ig in &pos_rules {
                    unmatched.push(ig.pattern.clone());
                }
                for ig in &neg_rules {
                    unmatched.push(format!("!{}", ig.pattern));
                }
                return Ok((unmatched, false));
            }
            if pos_rules.len() > 1 {
                for ig in pos_rules.iter().take(MAX_UNMATCHED_IGNORE_CHECKS) {
                    let spec = [OsString::from(format!(":(top,glob){}", ig.pattern))];
                    if self.ls_matching_in_index(temp_index, &spec)?.is_empty() {
                        unmatched.push(ig.pattern.clone());
                    }
                }
                if pos_rules.len() > MAX_UNMATCHED_IGNORE_CHECKS {
                    capped = true;
                }
            }
        }

        if !neg_rules.is_empty() && had_positive_matches {
            let mut kept: HashSet<Vec<u8>> = HashSet::new();
            if check_unmatched {
                let remove_set: HashSet<&[u8]> = to_remove.iter().map(Vec::as_slice).collect();
                let check_count = neg_rules.len().min(MAX_UNMATCHED_IGNORE_CHECKS);
                for ig in &neg_rules[..check_count] {
                    let specs = negative_rule_pathspecs(ig);
                    let matches = self.ls_matching_in_index(temp_index, &specs)?;
                    if !matches.iter().any(|p| remove_set.contains(p.as_slice())) {
                        unmatched.push(format!("!{}", ig.pattern));
                    }
                    kept.extend(matches);
                }
                if neg_rules.len() > check_count {
                    capped = true;
                    let mut rest_specs: Vec<OsString> = Vec::new();
                    for ig in &neg_rules[check_count..] {
                        rest_specs.extend(negative_rule_pathspecs(ig));
                    }
                    kept.extend(self.ls_matching_in_index(temp_index, &rest_specs)?);
                }
            } else {
                let mut negatives: Vec<OsString> = Vec::new();
                for ig in &neg_rules {
                    negatives.extend(negative_rule_pathspecs(ig));
                }
                kept.extend(self.ls_matching_in_index(temp_index, &negatives)?);
            }
            if !kept.is_empty() {
                to_remove.retain(|p| !kept.contains(p));
            }
        }

        if !to_remove.is_empty() {
            self.remove_paths_from_index(temp_index, &to_remove)?;
        }
        Ok((unmatched, capped))
    }

    /// Return up to `limit` paths that differ between two tree hashes, plus the
    /// count of any additional differing paths beyond `limit`.
    ///
    /// Streams `git diff-tree -r --name-only -z` so Rust-side memory stays
    /// O(`limit`) and discards git stderr to prevent pipe deadlocks.
    pub fn diff_tree_paths(
        &self,
        before: &TreeHash,
        after: &TreeHash,
        limit: usize,
    ) -> Result<TreeDiffSummary, GitError> {
        let use_no_lazy_fetch = git_supports_no_lazy_fetch();
        if !use_no_lazy_fetch && self.has_promisor_remote() {
            return Err(GitError::CommandFailed {
                command: "git diff-tree",
                stderr: "skipping diff-tree on partial clone without --no-lazy-fetch".into(),
            });
        }

        let mut cmd = Command::new("git");
        for var in GIT_REPO_ENV_VARS.iter().chain(GIT_PATHSPEC_ENV_VARS) {
            cmd.env_remove(var);
        }
        if use_no_lazy_fetch {
            cmd.arg("--no-lazy-fetch");
        }
        let mut child = cmd
            .args([
                "diff-tree",
                "-r",
                "--name-only",
                "-z",
                before.as_str(),
                after.as_str(),
            ])
            .current_dir(&self.work_tree)
            .env("LC_ALL", "C")
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_NO_LAZY_FETCH", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| GitError::Spawn {
                command: "git diff-tree",
                source,
            })?;

        let mut reader = BufReader::new(child.stdout.take().expect("stdout was piped"));
        let mut paths = Vec::with_capacity(limit);
        let mut extra = 0usize;
        let mut includes_config = false;
        let mut rec = Vec::new();
        let config_bytes = crate::config::CONFIG_FILE_NAME.as_bytes();
        loop {
            rec.clear();
            let n = reader
                .read_until(0, &mut rec)
                .map_err(|source| GitError::Io {
                    context: "failed reading `git diff-tree` output",
                    source,
                })?;
            if n == 0 {
                break;
            }
            if rec.last() == Some(&0) {
                rec.pop();
            }
            if rec.is_empty() {
                continue;
            }
            if rec.as_slice() == config_bytes {
                includes_config = true;
            }
            if paths.len() < limit {
                paths.push(sanitize_terminal_text(&String::from_utf8_lossy(&rec)));
            } else {
                extra += 1;
            }
        }
        drop(reader);

        let status = child.wait().map_err(|source| GitError::Io {
            context: "failed waiting for `git diff-tree`",
            source,
        })?;
        if !status.success() {
            return Err(GitError::CommandFailed {
                command: "git diff-tree",
                stderr: String::new(),
            });
        }

        Ok(TreeDiffSummary {
            paths,
            extra,
            includes_config,
        })
    }

    fn remove_matching_from_index(
        &self,
        temp_index: &Path,
        pathspecs: &[OsString],
    ) -> Result<(), GitError> {
        let paths = self.ls_matching_in_index(temp_index, pathspecs)?;
        if paths.is_empty() {
            return Ok(());
        }
        self.remove_paths_from_index(temp_index, &paths)
    }

    fn ls_matching_in_index(
        &self,
        temp_index: &Path,
        pathspecs: &[OsString],
    ) -> Result<Vec<Vec<u8>>, GitError> {
        let mut ls_cmd = self.git_with_temp_index(temp_index);
        ls_cmd.args(["ls-files", "-z", "--"]).args(pathspecs);
        let ls_out = ls_cmd.output().map_err(|source| GitError::Spawn {
            command: "git ls-files",
            source,
        })?;
        if !ls_out.status.success() {
            return Err(GitError::CommandFailed {
                command: "git ls-files",
                stderr: String::from_utf8_lossy(&ls_out.stderr).into_owned(),
            });
        }
        Ok(ls_out
            .stdout
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    fn remove_paths_from_index(
        &self,
        temp_index: &Path,
        paths: &[Vec<u8>],
    ) -> Result<(), GitError> {
        let mut child = self
            .git_with_temp_index(temp_index)
            .args(["update-index", "--force-remove", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| GitError::Spawn {
                command: "git update-index",
                source,
            })?;

        // Feed paths in reverse sorted order so git removes from the tail of the
        // index array in O(N) instead of O(N^2) memmoves on large monorepos.
        let mut stdin = child.stdin.take().expect("stdin was piped");
        let mut write_res = Ok(());
        for path in paths.iter().rev() {
            if let Err(err) = stdin.write_all(path).and_then(|()| stdin.write_all(b"\0")) {
                write_res = Err(err);
                break;
            }
        }
        drop(stdin);
        let out = child.wait_with_output().map_err(|source| GitError::Io {
            context: "failed waiting for `git update-index`",
            source,
        })?;
        if !out.status.success() {
            return Err(GitError::CommandFailed {
                command: "git update-index",
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        write_res.map_err(|source| GitError::Io {
            context: "failed writing paths to `git update-index`",
            source,
        })?;
        Ok(())
    }

    fn is_sparse_checkout(&self) -> Result<bool, GitError> {
        let mut cmd = Command::new("git");
        for var in GIT_REPO_ENV_VARS {
            cmd.env_remove(var);
        }
        let out = cmd
            .args([
                "config",
                "--type=bool",
                "--default=false",
                "core.sparseCheckout",
            ])
            .current_dir(&self.work_tree)
            .env("LC_ALL", "C")
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.work_tree)
            .stdin(Stdio::null())
            .output()
            .map_err(|source| GitError::Spawn {
                command: "git config",
                source,
            })?;

        if !out.status.success() {
            return Err(GitError::CommandFailed {
                command: "git config",
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }

        Ok(out.stdout.trim_ascii() == b"true")
    }

    fn has_promisor_remote(&self) -> bool {
        let mut cmd = Command::new("git");
        for var in GIT_REPO_ENV_VARS {
            cmd.env_remove(var);
        }
        cmd.args([
            "config",
            "--get-regexp",
            r"^(extensions\.partialclone|remote\..*\.(promisor|partialclonefilter))$",
        ])
        .current_dir(&self.work_tree)
        .env("LC_ALL", "C")
        .env("GIT_DIR", &self.git_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    }

    fn clear_hidden_index_flags(
        &self,
        temp_index: &Path,
        orig_mtime: Option<SystemTime>,
    ) -> Result<(), GitError> {
        let out = self
            .git_with_temp_index(temp_index)
            .args(["ls-files", "-v", "-z"])
            .output()
            .map_err(|source| GitError::Spawn {
                command: "git ls-files -v",
                source,
            })?;

        if !out.status.success() {
            return Err(GitError::CommandFailed {
                command: "git ls-files -v",
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }

        // `git ls-files -v -z` prefixes each NUL-terminated record with `<tag> `:
        // `S` marks skip-worktree and lowercase marks assume-unchanged.
        let mut flagged_paths = Vec::new();
        for rec in out.stdout.split(|&b| b == 0) {
            if rec.len() >= 2 && rec[1] == b' ' && (rec[0] == b'S' || rec[0].is_ascii_lowercase()) {
                flagged_paths.extend_from_slice(&rec[2..]);
                flagged_paths.push(0);
            }
        }
        if flagged_paths.is_empty() {
            return Ok(());
        }

        // `git update-index --stdin` only honors one bit-clearing flag per
        // invocation, and `S` can mask `assume-unchanged` on the same entry, so
        // clear both flags in separate passes over all flagged entries.
        for flag in ["--no-assume-unchanged", "--no-skip-worktree"] {
            let mut child = self
                .git_with_temp_index(temp_index)
                .args(["update-index", flag, "-z", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|source| GitError::Spawn {
                    command: "git update-index",
                    source,
                })?;

            let write_res = child
                .stdin
                .take()
                .expect("stdin was piped")
                .write_all(&flagged_paths);
            let upd_out = child.wait_with_output().map_err(|source| GitError::Io {
                context: "failed waiting for `git update-index`",
                source,
            })?;
            if !upd_out.status.success() {
                return Err(GitError::CommandFailed {
                    command: "git update-index",
                    stderr: String::from_utf8_lossy(&upd_out.stderr).into_owned(),
                });
            }
            write_res.map_err(|source| GitError::Io {
                context: "failed writing paths to `git update-index`",
                source,
            })?;
        }

        if let Some(mtime) = orig_mtime {
            set_file_mtime(temp_index, mtime)?;
        }
        Ok(())
    }

    fn git_with_temp_index(&self, temp_index: &Path) -> Command {
        let mut cmd = Command::new("git");
        for var in GIT_REPO_ENV_VARS.iter().chain(GIT_PATHSPEC_ENV_VARS) {
            cmd.env_remove(var);
        }
        cmd.args([
            "-c",
            "core.splitIndex=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .current_dir(&self.work_tree)
        .stdin(Stdio::null())
        .env("LC_ALL", "C")
        .env("GIT_DIR", &self.git_dir)
        .env("GIT_WORK_TREE", &self.work_tree)
        .env("GIT_INDEX_FILE", temp_index);
        cmd
    }
}

fn git_supports_no_lazy_fetch() -> bool {
    static SUPPORTS: OnceLock<bool> = OnceLock::new();
    *SUPPORTS.get_or_init(|| {
        Command::new("git")
            .args(["--no-lazy-fetch", "--version"])
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn negative_rule_pathspecs(ig: &IgnoreRule) -> Vec<OsString> {
    let mut specs = Vec::with_capacity(2);
    // For negated directory rules like `!docs/sub/` (normalized to `docs/sub/**`),
    // also match `docs/sub` directly so submodules and symlinks at that path are
    // re-included too.
    if let Some(prefix) = ig.pattern.strip_suffix("/**")
        && !prefix.is_empty()
    {
        specs.push(OsString::from(format!(":(top,glob){prefix}")));
    }
    specs.push(OsString::from(format!(":(top,glob){}", ig.pattern)));
    specs
}

fn pathspec_with_prefix(prefix: &str, rel: &Path) -> OsString {
    let mut spec = OsString::from(prefix);
    spec.push(rel.as_os_str());
    spec
}

fn create_unique_temp_dir(parent: &Path) -> Result<PathBuf, GitError> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());

    for attempt in 0..1024u32 {
        let seq = TEMP_INDEX_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("dejatest-index-{pid}-{nanos}-{seq}-{attempt}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(GitError::Io {
                    context: "failed to create temporary git index directory",
                    source,
                });
            }
        }
    }

    Err(GitError::Io {
        context: "failed to allocate unique temporary git index directory",
        source: io::Error::new(io::ErrorKind::AlreadyExists, "exhausted temp dir attempts"),
    })
}

fn copy_index_preserving_mtime(src: &Path, dst: &Path) -> Result<Option<SystemTime>, GitError> {
    let meta = match fs::metadata(src) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(GitError::Io {
                context: "failed to read git index metadata",
                source,
            });
        }
    };
    let mtime = meta.modified().ok();

    if let Err(source) = fs::copy(src, dst) {
        if source.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(GitError::Io {
            context: "failed to copy git index to temporary index",
            source,
        });
    }

    if let Some(mtime) = mtime {
        set_file_mtime(dst, mtime)?;
    }

    Ok(mtime)
}

fn set_file_mtime(path: &Path, mtime: SystemTime) -> Result<(), GitError> {
    File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(mtime))
        .map_err(|source| GitError::Io {
            context: "failed to preserve temporary git index mtime",
            source,
        })
}

fn split_git_lines(stdout: &[u8]) -> Vec<&[u8]> {
    let trimmed = stdout.strip_suffix(b"\n").unwrap_or(stdout);
    #[cfg(windows)]
    {
        trimmed
            .split(|&b| b == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            .collect()
    }
    #[cfg(not(windows))]
    {
        trimmed.split(|&b| b == b'\n').collect()
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
fn bytes_to_path(bytes: &[u8]) -> Result<PathBuf, GitError> {
    use std::os::unix::ffi::OsStringExt;
    Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: &[u8]) -> Result<PathBuf, GitError> {
    let s = std::str::from_utf8(bytes).map_err(|err| GitError::InvalidOutput {
        command: "git rev-parse",
        detail: err.to_string(),
    })?;
    Ok(PathBuf::from(OsString::from(s)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_INDEX_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "dejatest-git-test-{label}-{}-{seq}",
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

    fn run_git(dir: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        for var in GIT_REPO_ENV_VARS {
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
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn tree_hash_lifecycle_worktrees_and_racy_clean() {
        let tmp = TempDir::new("lifecycle");
        let repo_dir = tmp.0.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();

        assert!(matches!(
            GitRepo::discover(&tmp.0),
            Err(GitError::NotAGitRepo)
        ));

        run_git(&repo_dir, &["init", "-q"]);
        let repo = GitRepo::discover(&repo_dir).unwrap();
        assert_eq!(repo.rel_cwd, Path::new(""));

        let empty_hash = repo.tree_hash().unwrap();
        assert_eq!(empty_hash.short().len(), 7);
        assert!(!repo.index_path.exists(), "real index must not be created");

        fs::write(repo_dir.join(".gitignore"), "*.log\n").unwrap();
        fs::write(repo_dir.join("app.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", ".gitignore", "app.txt"]);
        run_git(&repo_dir, &["commit", "-q", "-m", "init"]);

        let h_v1 = repo.tree_hash().unwrap();
        assert_ne!(h_v1, empty_hash);

        fs::write(repo_dir.join("debug.log"), "noise\n").unwrap();
        assert_eq!(
            repo.tree_hash().unwrap(),
            h_v1,
            "ignored file must not affect hash"
        );

        fs::write(repo_dir.join("new.txt"), "hello\n").unwrap();
        let h_untracked = repo.tree_hash().unwrap();
        assert_ne!(h_untracked, h_v1, "untracked file must change hash");
        assert_eq!(
            repo.diff_tree_paths(&h_v1, &h_untracked, 5).unwrap(),
            TreeDiffSummary {
                paths: vec!["new.txt".to_string()],
                extra: 0,
                includes_config: false,
            }
        );

        // Racy-clean regression: record `past` mtime in the index, then write a same-size edit
        // carrying the exact same `past` mtime so git must rely on the index's preserved mtime.
        run_git(&repo_dir, &["config", "core.trustctime", "false"]);
        let past = SystemTime::now() - Duration::from_secs(10);
        set_mtime(&repo_dir.join("app.txt"), past);
        run_git(&repo_dir, &["update-index", "--refresh"]);
        set_mtime(&repo.index_path, past);

        fs::write(repo_dir.join("app.txt"), "v2\n").unwrap();
        set_mtime(&repo_dir.join("app.txt"), past);
        let h_racy = repo.tree_hash().unwrap();
        assert_ne!(h_racy, h_untracked, "racy same-size edit must change hash");

        fs::remove_file(repo_dir.join("new.txt")).unwrap();
        fs::write(repo_dir.join("app.txt"), "v1\n").unwrap();
        assert_eq!(
            repo.tree_hash().unwrap(),
            h_v1,
            "reverted tree must restore hash"
        );

        for flag in ["--assume-unchanged", "--skip-worktree"] {
            run_git(&repo_dir, &["update-index", flag, "app.txt"]);
            fs::write(repo_dir.join("app.txt"), "v3\n").unwrap();
            assert_ne!(
                repo.tree_hash().unwrap(),
                h_v1,
                "{flag} edit must change hash"
            );
            fs::write(repo_dir.join("app.txt"), "v1\n").unwrap();
            let clear = flag.replacen("--", "--no-", 1);
            run_git(&repo_dir, &["update-index", &clear, "app.txt"]);
        }
        let real_index_before = fs::read(&repo.index_path).unwrap();

        assert_worktree_and_sparse(&tmp.0, &repo_dir, &repo, &h_v1);

        // Real index is untouched and no temporary index dirs leak.
        assert_eq!(fs::read(&repo.index_path).unwrap(), real_index_before);

        assert_filtered_tree_hashing(&repo_dir, &repo);

        let leftovers: Vec<_> = fs::read_dir(&repo.git_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("dejatest-index-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp index dirs leaked: {leftovers:?}"
        );
    }

    fn assert_worktree_and_sparse(root: &Path, repo_dir: &Path, repo: &GitRepo, h_v1: &TreeHash) {
        let wt_dir = root.join("wt");
        run_git(
            repo_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                wt_dir.to_str().unwrap(),
            ],
        );
        let wt_sub = wt_dir.join("apps/web");
        fs::create_dir_all(&wt_sub).unwrap();
        let wt_repo = GitRepo::discover(&wt_sub).unwrap();
        assert_eq!(wt_repo.rel_cwd, Path::new("apps/web/"));
        assert_eq!(
            fs::canonicalize(&wt_repo.common_dir).unwrap(),
            fs::canonicalize(&repo.common_dir).unwrap()
        );
        assert_eq!(wt_repo.tree_hash().unwrap(), *h_v1);

        let sparse_dir = root.join("sparse");
        run_git(
            repo_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sparse-branch",
                sparse_dir.to_str().unwrap(),
            ],
        );
        run_git(&sparse_dir, &["sparse-checkout", "init", "--cone"]);
        assert!(matches!(
            GitRepo::discover(&sparse_dir),
            Err(GitError::SparseCheckoutUnsupported)
        ));
    }

    fn assert_filtered_tree_hashing(repo_dir: &Path, repo: &GitRepo) {
        fs::create_dir_all(repo_dir.join("docs")).unwrap();
        fs::create_dir_all(repo_dir.join("apps/[id]")).unwrap();
        fs::create_dir_all(repo_dir.join("backend")).unwrap();
        fs::create_dir_all(repo_dir.join("src/sub")).unwrap();
        fs::write(repo_dir.join("README.md"), "r1\n").unwrap();
        fs::write(repo_dir.join("docs/guide.txt"), "d1\n").unwrap();
        fs::write(repo_dir.join("docs/keep.md"), "k1\n").unwrap();
        fs::write(repo_dir.join("apps/[id]/page.ts"), "p1\n").unwrap();
        fs::write(repo_dir.join("backend/app.py"), "b1\n").unwrap();
        fs::write(repo_dir.join("backend/notes.md"), "m1\n").unwrap();
        fs::write(repo_dir.join("src/top.txt"), "top1\n").unwrap();
        fs::write(repo_dir.join("src/sub/a.txt"), "deep1\n").unwrap();
        // Existing gitignored file also listed in `ignore` must not break hashing.
        fs::write(repo_dir.join("debug.log"), "ignored\n").unwrap();

        let ignores = vec![
            IgnoreRule::exclude("docs/**"),
            IgnoreRule::include("docs/keep.md"),
            IgnoreRule::exclude("**/*.md"),
            IgnoreRule::exclude("src/*"),
            IgnoreRule::exclude("debug.log"),
        ];
        let h_ignored_1 = repo.tree_hash_filtered(&[], &ignores).unwrap();
        fs::write(repo_dir.join("docs/guide.txt"), "d2\n").unwrap();
        fs::write(repo_dir.join("README.md"), "r2\n").unwrap();
        fs::write(repo_dir.join("backend/notes.md"), "m2\n").unwrap();
        fs::write(repo_dir.join("src/top.txt"), "top2\n").unwrap();
        assert_eq!(
            repo.tree_hash_filtered(&[], &ignores).unwrap(),
            h_ignored_1,
            "ignored paths must not affect filtered hash"
        );

        // `!docs/keep.md` re-includes `docs/keep.md` despite `docs/**` and `**/*.md`.
        fs::write(repo_dir.join("docs/keep.md"), "k2\n").unwrap();
        let h_kept = repo.tree_hash_filtered(&[], &ignores).unwrap();
        assert_ne!(
            h_kept, h_ignored_1,
            "negated ignore exception must still invalidate hash"
        );

        // Single-prefix positive `docs/**` + wildcard exception `!**/keep.md` must still
        // re-include `docs/keep.md` (guards against git ls-files common-prefix exclude bug).
        let single_prefix_ignores = vec![
            IgnoreRule::exclude("docs/**"),
            IgnoreRule::include("**/keep.md"),
        ];
        let h_sp1 = repo
            .tree_hash_filtered(&[], &single_prefix_ignores)
            .unwrap();
        fs::write(repo_dir.join("docs/keep.md"), "k3\n").unwrap();
        assert_ne!(
            repo.tree_hash_filtered(&[], &single_prefix_ignores)
                .unwrap(),
            h_sp1,
            "wildcard exception under single-prefix positive must invalidate"
        );

        // `!docs/lnk/**` (from `!docs/lnk/`) re-includes a symlink at `docs/lnk`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("../src", repo_dir.join("docs/lnk")).unwrap();
            let lnk_ignores = vec![
                IgnoreRule::exclude("docs/**"),
                IgnoreRule::include("docs/lnk/**"),
            ];
            let h_lnk1 = repo.tree_hash_filtered(&[], &lnk_ignores).unwrap();
            let _ = fs::remove_file(repo_dir.join("docs/lnk"));
            symlink("../backend", repo_dir.join("docs/lnk")).unwrap();
            assert_ne!(
                repo.tree_hash_filtered(&[], &lnk_ignores).unwrap(),
                h_lnk1,
                "negated dir exception must re-include symlink at that path"
            );
            let _ = fs::remove_file(repo_dir.join("docs/lnk"));
        }

        // Literal `!dir/**` (non-negated) excludes files inside a directory named `!dir`.
        fs::create_dir_all(repo_dir.join("!dir")).unwrap();
        fs::write(repo_dir.join("!dir/note.txt"), "n1\n").unwrap();
        let literal_bang = vec![IgnoreRule::exclude("!dir/**")];
        let h_bang1 = repo.tree_hash_filtered(&[], &literal_bang).unwrap();
        fs::write(repo_dir.join("!dir/note.txt"), "n2\n").unwrap();
        assert_eq!(
            repo.tree_hash_filtered(&[], &literal_bang).unwrap(),
            h_bang1,
            "literal !dir ignore must exclude files inside !dir"
        );
        let _ = fs::remove_dir_all(repo_dir.join("!dir"));

        // Re-anchor `h_kept` after docs/keep.md edit above.
        let h_kept = repo.tree_hash_filtered(&[], &ignores).unwrap();

        // `src/*` must NOT omit untracked `src/sub/a.txt` (both normal & assume-unchanged index).
        fs::write(repo_dir.join("src/sub/a.txt"), "deep2\n").unwrap();
        let h_deep = repo.tree_hash_filtered(&[], &ignores).unwrap();
        assert_ne!(
            h_deep, h_kept,
            "untracked nested file under src/* must still invalidate"
        );
        run_git(repo_dir, &["update-index", "--assume-unchanged", "app.txt"]);
        fs::write(repo_dir.join("src/sub/a.txt"), "deep3\n").unwrap();
        assert_ne!(
            repo.tree_hash_filtered(&[], &ignores).unwrap(),
            h_deep,
            "assume-unchanged fallback must preserve src/* semantics"
        );
        run_git(
            repo_dir,
            &["update-index", "--no-assume-unchanged", "app.txt"],
        );

        // Partially staged file outside scope must not fail filtered hashing.
        fs::write(repo_dir.join("app.txt"), "staged\n").unwrap();
        run_git(repo_dir, &["add", "app.txt"]);
        fs::write(repo_dir.join("app.txt"), "worktree-newer\n").unwrap();

        let scopes = vec![PathBuf::from("apps/[id]"), PathBuf::from("backend")];
        let h_scoped_1 = repo.tree_hash_filtered(&scopes, &ignores).unwrap();
        fs::write(repo_dir.join("app.txt"), "outside-scope\n").unwrap();
        assert_eq!(
            repo.tree_hash_filtered(&scopes, &ignores).unwrap(),
            h_scoped_1,
            "out-of-scope edit must not affect scoped hash"
        );
        fs::write(repo_dir.join("apps/[id]/page.ts"), "p2\n").unwrap();
        assert_ne!(
            repo.tree_hash_filtered(&scopes, &ignores).unwrap(),
            h_scoped_1,
            "in-scope edit with literal pathspec brackets must invalidate hash"
        );

        // Force-added tracked file matching `.gitignore` must stay tracked even
        // when an unrelated file has `assume-unchanged`.
        fs::write(repo_dir.join("backend/tracked.log"), "log1\n").unwrap();
        run_git(repo_dir, &["add", "-f", "backend/tracked.log"]);
        run_git(repo_dir, &["update-index", "--assume-unchanged", "app.txt"]);
        let h_forced_1 = repo
            .tree_hash_filtered(&[PathBuf::from("backend")], &[])
            .unwrap();
        fs::write(repo_dir.join("backend/tracked.log"), "log2\n").unwrap();
        assert_ne!(
            repo.tree_hash_filtered(&[PathBuf::from("backend")], &[])
                .unwrap(),
            h_forced_1,
            "tracked force-added file matching .gitignore must invalidate under assume-unchanged"
        );
        run_git(
            repo_dir,
            &["update-index", "--no-assume-unchanged", "app.txt"],
        );
        run_git(repo_dir, &["rm", "-f", "--cached", "backend/tracked.log"]);

        // Filters excluding everything must fail closed with EmptyFilteredTree.
        assert!(matches!(
            repo.tree_hash_filtered(&[], &[IgnoreRule::exclude("**")]),
            Err(GitError::EmptyFilteredTree)
        ));

        // Restore working tree and real index state we touched.
        fs::write(repo_dir.join("app.txt"), "v1\n").unwrap();
        run_git(repo_dir, &["add", "app.txt"]);
        let _ = fs::remove_file(repo_dir.join("README.md"));
        let _ = fs::remove_dir_all(repo_dir.join("docs"));
        let _ = fs::remove_dir_all(repo_dir.join("apps"));
        let _ = fs::remove_dir_all(repo_dir.join("backend"));
        let _ = fs::remove_dir_all(repo_dir.join("src"));
    }
}
