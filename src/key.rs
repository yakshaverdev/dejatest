use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::git::TreeHash;

const KEY_VERSION: &[u8] = b"dejatest-key-v1";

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

/// Identifies a resolved executable without erasing symlink identity.
///
/// `invocation` preserves the symlink's own directory/name (needed for Python
/// virtualenvs and mise shims), while `canonical` captures the resolved target
/// so symlinked version upgrades (e.g. Homebrew) still invalidate the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramIdentity {
    pub invocation: PathBuf,
    pub canonical: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CacheKeyInput<'a> {
    pub tree_hash: &'a TreeHash,
    pub rel_cwd: &'a Path,
    pub command: &'a [OsString],
    pub resolved_program: Option<&'a ProgramIdentity>,
    pub env: Vec<(OsString, Option<OsString>)>,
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
    DEFAULT_ENV_VARS
        .iter()
        .map(|&name| (OsString::from(name), env::var_os(name)))
        .collect()
}

/// Resolve `program` to a [`ProgramIdentity`] for cache keying, skipping any
/// `PATH` entry that points to the current `dejatest` executable itself (when
/// `program` is a bare command name other than `dejatest`).
///
/// Paths inside `work_tree` are stripped to relative paths so identical
/// checkouts across different worktrees still share a cache key.
#[must_use]
pub fn resolve_program_for_key(
    program: &OsStr,
    cwd: &Path,
    work_tree: &Path,
) -> Option<ProgramIdentity> {
    let skip: Vec<PathBuf> = should_skip_self_exe(program)
        .then(|| env::current_exe().ok())
        .flatten()
        .into_iter()
        .collect();
    resolve_program_with_path_skipping(
        program,
        cwd,
        work_tree,
        env::var_os("PATH").as_deref(),
        &skip,
    )
}

#[must_use]
pub fn resolve_program_with_path(
    program: &OsStr,
    cwd: &Path,
    work_tree: &Path,
    path_env: Option<&OsStr>,
) -> Option<ProgramIdentity> {
    resolve_program_with_path_skipping(program, cwd, work_tree, path_env, &[])
}

pub(crate) fn resolve_program_with_path_skipping(
    program: &OsStr,
    cwd: &Path,
    work_tree: &Path,
    path_env: Option<&OsStr>,
    skip_paths: &[PathBuf],
) -> Option<ProgramIdentity> {
    let raw = resolve_executable_skipping(program, cwd, path_env, skip_paths)?;
    Some(program_identity_for_path(&raw, work_tree))
}

#[must_use]
pub fn program_identity_for_path(raw: &Path, work_tree: &Path) -> ProgramIdentity {
    let canonical_wt = std::fs::canonicalize(work_tree).unwrap_or_else(|_| work_tree.to_path_buf());
    let invocation = normalize_against_worktree(canonicalize_parent(raw), &canonical_wt);
    let canonical = normalize_against_worktree(
        std::fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf()),
        &canonical_wt,
    );
    ProgramIdentity {
        invocation,
        canonical,
    }
}

fn should_skip_self_exe(program: &OsStr) -> bool {
    let p = Path::new(program);
    p.components().count() == 1 && p != Path::new("dejatest") && p != Path::new("dejatest.exe")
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

pub(crate) fn resolve_executable_skipping(
    program: &OsStr,
    cwd: &Path,
    path_env: Option<&OsStr>,
    skip_paths: &[PathBuf],
) -> Option<PathBuf> {
    let prog_path = Path::new(program);
    if prog_path.components().count() > 1 {
        let candidate = cwd.join(prog_path);
        return is_executable_file(&candidate).then_some(candidate);
    }

    let path_env = path_env?;
    for dir in env::split_paths(path_env) {
        let candidate = cwd.join(dir).join(prog_path);
        if !is_executable_file(&candidate) {
            continue;
        }
        if skip_paths.iter().any(|skip| same_file(&candidate, skip)) {
            continue;
        }
        return Some(candidate);
    }
    None
}

/// Compare two paths by file identity (dev+ino on Unix, canonical path fallback)
/// so symlinks, hardlinks, and relative spellings of the same binary all match.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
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
        })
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
        };
        let upgraded = ProgramIdentity {
            invocation: PathBuf::from("/usr/bin/mix"),
            canonical: PathBuf::from("/opt/elixir-1.18/bin/mix"),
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
                "unset vs empty env",
                make_key(&t_a, "", &cmd, Some(&prog), empty_ci),
            ),
        ];
        for (label, variant) in variants {
            assert_ne!(base, variant, "case must invalidate key: {label}");
        }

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

        // In-worktree relative PATH entry resolves against `cwd` and strips worktree prefix.
        let wt_id = resolve_program_with_path(OsStr::new("run"), &wt, &wt, Some(OsStr::new("bin")))
            .unwrap();
        assert_eq!(wt_id.invocation, Path::new("bin/run"));
        assert_eq!(wt_id.canonical, Path::new("bin/run"));

        // Two virtualenvs symlinking the same binary keep distinct identities.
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
        assert_ne!(
            id1, id2,
            "full ProgramIdentity must distinguish virtualenvs"
        );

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
