use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_INDEX_COUNTER: AtomicU64 = AtomicU64::new(0);

const GIT_REPO_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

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
        let temp_dir = create_unique_temp_dir(&self.git_dir)?;
        let _guard = TempIndexDirGuard {
            dir: temp_dir.clone(),
        };
        let temp_index = temp_dir.join("index");

        // Seed the temp index from the real index so `git add -A` reuses git's
        // stat cache, preserving mtime so git's racy-clean check stays intact.
        // If any entry carries `assume-unchanged` or `skip-worktree`, drop the
        // seeded index so `git add -A` hashes the true on-disk working tree.
        copy_index_preserving_mtime(&self.index_path, &temp_index)?;
        if temp_index.exists() && self.index_has_hidden_flags(&temp_index)? {
            let _ = fs::remove_file(&temp_index);
        }

        let add_out = self
            .git_with_temp_index(&temp_index)
            .args(["add", "-A"])
            .output()
            .map_err(|source| GitError::Spawn {
                command: "git add -A",
                source,
            })?;

        if !add_out.status.success() {
            return Err(GitError::CommandFailed {
                command: "git add -A",
                stderr: String::from_utf8_lossy(&add_out.stderr).into_owned(),
            });
        }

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

        TreeHash::parse(raw_hash.clone()).ok_or_else(|| GitError::InvalidOutput {
            command: "git write-tree",
            detail: format!("invalid tree hash `{raw_hash}`"),
        })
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

    fn index_has_hidden_flags(&self, temp_index: &Path) -> Result<bool, GitError> {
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

        // `git ls-files -v -z` prefixes each NUL-terminated record with a single
        // status byte: `S` marks skip-worktree and lowercase marks assume-unchanged.
        let has_flags = out
            .stdout
            .split(|&b| b == 0)
            .filter_map(|rec| rec.first().copied())
            .any(|tag| tag == b'S' || tag.is_ascii_lowercase());
        Ok(has_flags)
    }

    fn git_with_temp_index(&self, temp_index: &Path) -> Command {
        let mut cmd = Command::new("git");
        for var in GIT_REPO_ENV_VARS {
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

fn copy_index_preserving_mtime(src: &Path, dst: &Path) -> Result<(), GitError> {
    let meta = match fs::metadata(src) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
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
            return Ok(());
        }
        return Err(GitError::Io {
            context: "failed to copy git index to temporary index",
            source,
        });
    }

    if let Some(mtime) = mtime {
        File::options()
            .write(true)
            .open(dst)
            .and_then(|f| f.set_modified(mtime))
            .map_err(|source| GitError::Io {
                context: "failed to preserve temporary git index mtime",
                source,
            })?;
    }

    Ok(())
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
}
