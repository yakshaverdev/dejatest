use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{
    ConfigDigests, LOCAL_CONFIG_DISPLAY_LABEL, RepoConfig, hash_extra_files, hash_in_repo_program,
    resolve_scopes,
};
use crate::git::{GitRepo, TreeHash, sanitize_terminal_text};
use crate::key::{CacheKey, CacheKeyInput, ProgramIdentity, collect_env, resolve_program_for_key};
use crate::runner::{
    ACTIVE_ENV_VAR, DEFAULT_MAX_CAPTURE_BYTES, OutputLog, RunError, run_command,
    run_command_with_sinks,
};
use crate::stats::{EventLog, RunEvent};

const ENTRY_MAGIC: &[u8; 4] = b"DJT1";
const HEADER_PREFIX_LEN: usize = 8; // 4-byte magic + 4-byte metadata length
const MAX_META_BYTES: usize = 64 * 1024;
const MAX_LAST_PASS_BYTES: u64 = 64 * 1024;
const MAX_LAST_PASS_HISTORY: usize = 5;
const MAX_ENTRY_BYTES: u64 =
    (DEFAULT_MAX_CAPTURE_BYTES + MAX_META_BYTES + HEADER_PREFIX_LEN) as u64;
const DEFAULT_MAX_ENTRIES: usize = 500;
const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
const STALE_TMP_AGE: Duration = Duration::from_secs(3_600);
const MAX_KEY_RECOMPUTE_ATTEMPTS: usize = 4;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EntryMeta {
    pub tree_hash: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub created_unix_secs: u64,
    #[serde(default)]
    pub created_unix_ms: Option<u64>,
    pub output_len: u64,
    pub output_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub meta: EntryMeta,
    pub output: OutputLog,
}

impl CacheEntry {
    #[must_use]
    pub fn from_run(
        tree_hash: &TreeHash,
        exit_code: i32,
        duration: Duration,
        output: OutputLog,
    ) -> Self {
        let framed = output.as_framed_bytes();
        let now_ms = unix_now_ms();
        let meta = EntryMeta {
            tree_hash: tree_hash.as_str().to_string(),
            exit_code,
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            created_unix_secs: now_ms / 1_000,
            created_unix_ms: Some(now_ms),
            output_len: u64::try_from(framed.len()).unwrap_or(u64::MAX),
            output_sha256: sha256_hex(framed),
        };
        Self { meta, output }
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let meta_bytes = serde_json::to_vec(&self.meta)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let meta_len = u32::try_from(meta_bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "metadata exceeds u32"))?;
        let framed = self.output.as_framed_bytes();

        let mut buf = Vec::with_capacity(HEADER_PREFIX_LEN + meta_bytes.len() + framed.len());
        buf.extend_from_slice(ENTRY_MAGIC);
        buf.extend_from_slice(&meta_len.to_le_bytes());
        buf.extend_from_slice(&meta_bytes);
        buf.extend_from_slice(framed);
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < HEADER_PREFIX_LEN || &bytes[..4] != ENTRY_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid cache entry header",
            ));
        }
        let len_bytes: [u8; 4] = bytes[4..8].try_into().expect("4-byte metadata length");
        let meta_len = u32::from_le_bytes(len_bytes) as usize;
        if meta_len > MAX_META_BYTES || bytes.len() - HEADER_PREFIX_LEN < meta_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid cache metadata length",
            ));
        }
        let meta_end = HEADER_PREFIX_LEN + meta_len;
        let meta: EntryMeta = serde_json::from_slice(&bytes[HEADER_PREFIX_LEN..meta_end])
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if TreeHash::parse(meta.tree_hash.clone()).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid tree hash in cache metadata",
            ));
        }

        let payload = &bytes[meta_end..];
        let payload_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        if payload_len != meta.output_len || sha256_hex(payload) != meta.output_sha256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache output failed integrity check",
            ));
        }

        let output = OutputLog::from_framed_bytes(payload.to_vec())?;
        Ok(Self { meta, output })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LastPassRecord {
    tree_hash: String,
    /// Per-record random salt mixed into `env_hashes` and `raw_env_digest`.
    env_salt: String,
    /// Salted SHA-256 digests of set env values keyed by sanitized var name
    /// (omitted when the map would exceed `MAX_LAST_PASS_BYTES`).
    #[serde(default)]
    env_hashes: BTreeMap<String, String>,
    #[serde(default)]
    env_hashes_omitted: bool,
    raw_env_digest: String,
    env_patterns_digest: String,
    scopes_digest: String,
    ignores_digest: String,
    extra_files_hash: Option<String>,
    program_identity_hash: String,
    program_content_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LastPassHistory {
    records: Vec<LastPassRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredLastPass {
    History(LastPassHistory),
    Single(Box<LastPassRecord>),
}

struct LastPassWrite<'a> {
    id: &'a str,
    record: &'a LastPassRecord,
    env_snapshot: &'a [(OsString, Option<OsString>)],
}

enum LoadOutcome {
    Hit(CacheEntry),
    Expired { age_ms: u64, limit: Duration },
    Miss,
}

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

#[derive(Debug)]
pub enum CacheError {
    Io {
        context: &'static str,
        source: io::Error,
    },
    Run(RunError),
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Run(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Run(err) => Some(err),
        }
    }
}

impl From<RunError> for CacheError {
    fn from(err: RunError) -> Self {
        Self::Run(err)
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Shared on-disk cache living inside `<git-common-dir>/dejatest/`.
#[derive(Debug, Clone)]
pub struct CacheStore {
    root: PathBuf,
    max_entries: usize,
    max_bytes: u64,
}

impl CacheStore {
    #[must_use]
    pub fn for_common_dir(common_dir: &Path) -> Self {
        Self::with_limits(
            common_dir.join("dejatest"),
            DEFAULT_MAX_ENTRIES,
            DEFAULT_MAX_BYTES,
        )
    }

    #[must_use]
    pub fn with_limits(root: PathBuf, max_entries: usize, max_bytes: u64) -> Self {
        Self {
            root,
            max_entries,
            max_bytes,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn entries_dir(&self) -> PathBuf {
        self.root.join("entries")
    }

    fn locks_dir(&self) -> PathBuf {
        self.root.join("locks")
    }

    fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn last_dir(&self) -> PathBuf {
        self.root.join("last")
    }

    fn entry_path(&self, key: &CacheKey) -> PathBuf {
        self.entries_dir().join(format!("{}.bin", key.as_str()))
    }

    fn last_path(&self, id: &str) -> PathBuf {
        self.last_dir().join(format!("{id}.json"))
    }

    /// Fixed 256-stripe lock path (`stripe-00.lock`..`stripe-ff.lock`) so lock
    /// files stay strictly bounded while never unlinking active lock inodes.
    fn lock_path(&self, key: &CacheKey) -> PathBuf {
        let stripe = &key.as_str()[..key.as_str().len().min(2)];
        self.locks_dir().join(format!("stripe-{stripe}.lock"))
    }

    #[must_use]
    pub fn load(&self, key: &CacheKey) -> Option<CacheEntry> {
        self.load_if_fresh(key, None)
    }

    /// Load a cached entry only if it exists, passes integrity checks, and is
    /// younger than `max_age` (when set). Expired entries do not bump LRU mtime.
    #[must_use]
    pub fn load_if_fresh(&self, key: &CacheKey, max_age: Option<Duration>) -> Option<CacheEntry> {
        match self.load_with_status(key, max_age) {
            LoadOutcome::Hit(entry) => Some(entry),
            LoadOutcome::Expired { .. } | LoadOutcome::Miss => None,
        }
    }

    fn load_with_status(&self, key: &CacheKey, max_age: Option<Duration>) -> LoadOutcome {
        self.load_entry_inner(key, max_age, true)
    }

    fn peek_with_status(&self, key: &CacheKey, max_age: Option<Duration>) -> LoadOutcome {
        self.load_entry_inner(key, max_age, false)
    }

    fn load_entry_inner(
        &self,
        key: &CacheKey,
        max_age: Option<Duration>,
        touch_lru: bool,
    ) -> LoadOutcome {
        let path = self.entry_path(key);
        let Ok(meta) = fs::metadata(&path) else {
            return LoadOutcome::Miss;
        };
        if meta.len() > MAX_ENTRY_BYTES {
            return LoadOutcome::Miss;
        }
        let Ok(bytes) = fs::read(&path) else {
            return LoadOutcome::Miss;
        };
        let Ok(entry) = CacheEntry::decode(&bytes) else {
            return LoadOutcome::Miss;
        };
        if entry.meta.exit_code != 0 {
            return LoadOutcome::Miss;
        }
        let now_ms = unix_now_ms();
        if is_entry_expired(&entry.meta, max_age, now_ms) {
            let created_ms = entry
                .meta
                .created_unix_ms
                .unwrap_or_else(|| entry.meta.created_unix_secs.saturating_mul(1_000));
            return LoadOutcome::Expired {
                age_ms: now_ms.saturating_sub(created_ms),
                limit: max_age.expect("expired implies max_age"),
            };
        }
        if touch_lru {
            // Best-effort touch so eviction behaves as LRU rather than FIFO.
            let _ = OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_modified(SystemTime::now()));
        }
        LoadOutcome::Hit(entry)
    }

    fn load_last_passes(&self, id: &str) -> Vec<LastPassRecord> {
        let path = self.last_path(id);
        let Ok(meta) = fs::metadata(&path) else {
            return Vec::new();
        };
        if meta.len() > MAX_LAST_PASS_BYTES {
            return Vec::new();
        }
        let Ok(bytes) = fs::read(&path) else {
            return Vec::new();
        };
        match serde_json::from_slice::<StoredLastPass>(&bytes) {
            Ok(StoredLastPass::History(h)) => h.records,
            Ok(StoredLastPass::Single(r)) => vec![*r],
            Err(_) => Vec::new(),
        }
    }

    fn write_last_pass_tmp(
        &self,
        id: &str,
        record: &LastPassRecord,
        env_snapshot: &[(OsString, Option<OsString>)],
    ) -> Result<TempFileGuard, CacheError> {
        let last_dir = self.last_dir();
        let tmp_dir = self.tmp_dir();
        fs::create_dir_all(&last_dir).map_err(|source| CacheError::Io {
            context: "failed to create cache last-pass directory",
            source,
        })?;
        fs::create_dir_all(&tmp_dir).map_err(|source| CacheError::Io {
            context: "failed to create cache tmp directory",
            source,
        })?;

        let mut records = Vec::with_capacity(MAX_LAST_PASS_HISTORY);
        records.push(record.clone());
        for existing in self.load_last_passes(id) {
            if records.len() >= MAX_LAST_PASS_HISTORY {
                break;
            }
            let same_non_env = existing.tree_hash == record.tree_hash
                && existing.scopes_digest == record.scopes_digest
                && existing.ignores_digest == record.ignores_digest
                && existing.env_patterns_digest == record.env_patterns_digest
                && existing.extra_files_hash == record.extra_files_hash
                && existing.program_identity_hash == record.program_identity_hash
                && existing.program_content_hash == record.program_content_hash;
            if same_non_env {
                let (_, cur_under_existing_salt) =
                    hash_env_with_salt(env_snapshot, &existing.env_salt);
                if cur_under_existing_salt == existing.raw_env_digest {
                    continue;
                }
            }
            records.push(existing);
        }

        let mut encoded = encode_bounded_history(&mut records)?;
        if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > MAX_LAST_PASS_BYTES {
            records.truncate(1);
            records[0].env_hashes.clear();
            records[0].env_hashes_omitted = true;
            encoded =
                serde_json::to_vec(&LastPassHistory { records }).map_err(|err| CacheError::Io {
                    context: "failed to encode reduced last-pass record",
                    source: io::Error::new(io::ErrorKind::InvalidData, err),
                })?;
        }
        let (tmp_path, mut tmp_file) = create_unique_tmp_file_mode(&tmp_dir, true)?;
        let guard = TempFileGuard::new(tmp_path);
        tmp_file
            .write_all(&encoded)
            .map_err(|source| CacheError::Io {
                context: "failed to write temporary last-pass record",
                source,
            })?;
        tmp_file.flush().map_err(|source| CacheError::Io {
            context: "failed to flush temporary last-pass record",
            source,
        })?;
        drop(tmp_file);
        Ok(guard)
    }

    pub fn remove(&self, key: &CacheKey) -> io::Result<()> {
        match fs::remove_file(self.entry_path(key)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub fn store(&self, key: &CacheKey, entry: &CacheEntry) -> Result<(), CacheError> {
        self.store_inner(key, entry, None)
    }

    fn store_with_last_pass(
        &self,
        key: &CacheKey,
        entry: &CacheEntry,
        last_id: &str,
        record: &LastPassRecord,
        env_snapshot: &[(OsString, Option<OsString>)],
    ) -> Result<(), CacheError> {
        self.store_inner(
            key,
            entry,
            Some(LastPassWrite {
                id: last_id,
                record,
                env_snapshot,
            }),
        )
    }

    fn store_inner(
        &self,
        key: &CacheKey,
        entry: &CacheEntry,
        last_pass: Option<LastPassWrite<'_>>,
    ) -> Result<(), CacheError> {
        let entries_dir = self.entries_dir();
        let tmp_dir = self.tmp_dir();
        fs::create_dir_all(&entries_dir).map_err(|source| CacheError::Io {
            context: "failed to create cache entries directory",
            source,
        })?;
        fs::create_dir_all(&tmp_dir).map_err(|source| CacheError::Io {
            context: "failed to create cache tmp directory",
            source,
        })?;

        let encoded = entry.encode().map_err(|source| CacheError::Io {
            context: "failed to encode cache entry",
            source,
        })?;

        let (tmp_path, mut tmp_file) = create_unique_tmp_file_mode(&tmp_dir, false)?;
        let mut guard = TempFileGuard::new(tmp_path.clone());
        tmp_file
            .write_all(&encoded)
            .map_err(|source| CacheError::Io {
                context: "failed to write temporary cache entry",
                source,
            })?;
        tmp_file.flush().map_err(|source| CacheError::Io {
            context: "failed to flush temporary cache entry",
            source,
        })?;
        drop(tmp_file);

        let dest = self.entry_path(key);
        fs::rename(&tmp_path, &dest).map_err(|source| CacheError::Io {
            context: "failed to commit cache entry",
            source,
        })?;
        guard.disarm();

        let _ = self.prune(&dest, last_pass);
        Ok(())
    }

    /// Acquire an exclusive advisory lock for `key`'s stripe.
    ///
    /// Returns `(lock_file, waited)` where `waited` is true if another process
    /// held the lock when we tried to acquire it.
    pub fn acquire_lock(
        &self,
        key: &CacheKey,
        tree: &TreeHash,
        mut notice_sink: impl Write,
    ) -> Result<(File, bool), CacheError> {
        let locks_dir = self.locks_dir();
        fs::create_dir_all(&locks_dir).map_err(|source| CacheError::Io {
            context: "failed to create cache locks directory",
            source,
        })?;

        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path(key))
            .map_err(|source| CacheError::Io {
                context: "failed to open cache lock file",
                source,
            })?;

        match lock_file.try_lock() {
            Ok(()) => Ok((lock_file, false)),
            Err(TryLockError::WouldBlock) => {
                let _ = writeln!(
                    notice_sink,
                    "dejatest: waiting for in-progress run (tree {})...",
                    tree.short()
                );
                let _ = notice_sink.flush();
                lock_file.lock().map_err(|source| CacheError::Io {
                    context: "failed to acquire cache lock",
                    source,
                })?;
                Ok((lock_file, true))
            }
            Err(TryLockError::Error(source)) => Err(CacheError::Io {
                context: "failed to lock cache key",
                source,
            }),
        }
    }

    fn prune(&self, keep_path: &Path, last_pass: Option<LastPassWrite<'_>>) -> io::Result<()> {
        fs::create_dir_all(self.locks_dir())?;
        let prune_lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.locks_dir().join("prune.lock"))?;

        // Serialize pruning and last-pass history read-merge-write across processes so
        // concurrent passes never overwrite each other's history and `last/` strictly
        // stays within `max_entries`.
        prune_lock.lock()?;

        self.sweep_stale_tmp_files();
        if let Some(lp) = last_pass {
            if self.max_entries > 0 {
                let last_dest = self.last_path(lp.id);
                let target_before_insert = if last_dest.exists() {
                    self.max_entries
                } else {
                    self.max_entries.saturating_sub(1)
                };
                if let Ok(mut tmp_guard) =
                    self.write_last_pass_tmp(lp.id, lp.record, lp.env_snapshot)
                    && self.prune_last_dir(Some(&last_dest), target_before_insert)
                    && fs::rename(&tmp_guard.path, &last_dest).is_ok()
                {
                    tmp_guard.disarm();
                }
            }
        } else {
            let _ = self.prune_last_dir(None, self.max_entries);
        }

        let mut items: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total_bytes: u64 = 0;

        for entry in fs::read_dir(self.entries_dir())? {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("bin") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let len = meta.len();
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            total_bytes = total_bytes.saturating_add(len);
            items.push((path, len, modified));
        }

        if items.len() <= self.max_entries && total_bytes <= self.max_bytes {
            return Ok(());
        }

        items.sort_by_key(|(_, _, mtime)| *mtime);
        let mut remaining_count = items.len();
        for (path, len, observed_mtime) in items {
            if remaining_count <= self.max_entries && total_bytes <= self.max_bytes {
                break;
            }
            if path == keep_path {
                continue;
            }
            // Skip entries refreshed concurrently after our directory scan.
            if let Ok(cur_meta) = fs::metadata(&path)
                && cur_meta.modified().unwrap_or(UNIX_EPOCH) > observed_mtime
            {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => {
                    remaining_count = remaining_count.saturating_sub(1);
                    total_bytes = total_bytes.saturating_sub(len);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    remaining_count = remaining_count.saturating_sub(1);
                    total_bytes = total_bytes.saturating_sub(len);
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    fn prune_last_dir(&self, keep_last_path: Option<&Path>, max_allowed: usize) -> bool {
        let Ok(entries) = fs::read_dir(self.last_dir()) else {
            return false;
        };
        let mut items: Vec<(PathBuf, SystemTime)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            items.push((path, meta.modified().unwrap_or(UNIX_EPOCH)));
        }
        if items.len() <= max_allowed {
            return true;
        }
        items.sort_by_key(|(_, mtime)| *mtime);
        let mut remaining = items.len();
        for (path, observed_mtime) in items {
            if remaining <= max_allowed {
                break;
            }
            if keep_last_path.is_some_and(|keep| keep == path) {
                continue;
            }
            if let Ok(cur_meta) = fs::metadata(&path)
                && cur_meta.modified().unwrap_or(UNIX_EPOCH) > observed_mtime
            {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => remaining = remaining.saturating_sub(1),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    remaining = remaining.saturating_sub(1);
                }
                Err(_) => {}
            }
        }
        remaining <= max_allowed
    }

    fn sweep_stale_tmp_files(&self) {
        let Ok(entries) = fs::read_dir(self.tmp_dir()) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).unwrap_or(Duration::ZERO) >= STALE_TMP_AGE {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Environment variable that forces a fresh run and replaces the cached entry.
pub const FRESH_ENV_VAR: &str = "DEJATEST_FRESH";

/// Environment variable that bypasses caching completely for a single invocation.
pub const DISABLE_ENV_VAR: &str = "DEJATEST_DISABLE";

/// Environment variable that prints cache decisions and dirty-tree paths to stderr.
pub const VERBOSE_ENV_VAR: &str = "DEJATEST_VERBOSE";

const MAX_DIRTY_PATHS_DISPLAYED: usize = 5;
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

/// Options controlling how [`execute_cached`] runs.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub fresh: bool,
    pub verbose: bool,
    pub scopes: Vec<OsString>,
}

struct RunSnapshot {
    tree: TreeHash,
    unmatched_ignores: Vec<String>,
    ignore_checks_capped: bool,
    missing_files: Vec<PathBuf>,
    config: RepoConfig,
    config_digests: ConfigDigests,
    extra_files_hash: Option<String>,
    scopes: Vec<PathBuf>,
    env_snapshot: Vec<(OsString, Option<OsString>)>,
    resolved_program: Option<ProgramIdentity>,
    program_content_hash: Option<String>,
    key_context: String,
    key: CacheKey,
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
    let compute_state = || compute_run_snapshot(&repo, command, cwd, &options.scopes, verbose);

    let (mut lock, snapshot, expired) = match prepare_locked_run(&store, fresh, &compute_state) {
        LockStep::Hit { entry, key_context } => {
            let ctx = verbose.then_some(key_context.as_str());
            return replay_and_log(&event_log, &repo.rel_cwd, command, &entry, ctx);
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
    let compute_post_state = || compute_run_snapshot(&repo, command, cwd, &options.scopes, false);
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

fn compute_run_snapshot(
    repo: &GitRepo,
    command: &[OsString],
    cwd: &Path,
    raw_scopes: &[OsString],
    verbose: bool,
) -> Result<RunSnapshot, String> {
    let loaded =
        RepoConfig::load_for_repo(&repo.work_tree, &repo.common_dir).map_err(|e| e.to_string())?;
    let scopes =
        resolve_scopes(raw_scopes, repo, &loaded.config.scopes).map_err(|e| e.to_string())?;
    let tree_report = repo
        .tree_hash_filtered_with_diagnostics(&scopes, &loaded.config.ignore, verbose)
        .map_err(|e| e.to_string())?;
    let tree = tree_report.hash;
    let unmatched_ignores = tree_report.unmatched_ignores;
    let ignore_checks_capped = tree_report.ignore_checks_capped;
    let extra_files =
        hash_extra_files(&repo.work_tree, &loaded.config.files).map_err(|e| e.to_string())?;
    let env_snapshot = collect_env(&loaded.config.env);
    let key_context = if verbose {
        format_key_context(
            &repo.rel_cwd,
            &scopes,
            &env_snapshot,
            &loaded.config.env,
            &extra_files.missing,
            &unmatched_ignores,
            ignore_checks_capped,
        )
    } else {
        String::new()
    };
    let resolved_program: Option<ProgramIdentity> = command
        .first()
        .and_then(|prog| resolve_program_for_key(prog, cwd, &repo.work_tree));
    let filtered = !scopes.is_empty() || loaded.config.ignore.iter().any(|r| !r.negated);
    let program_canonical_rel = resolved_program
        .as_ref()
        .filter(|p| filtered && p.canonical.is_relative())
        .map(|p| p.canonical.clone());
    let program_content_hash = match &program_canonical_rel {
        Some(rel) => hash_in_repo_program(&repo.work_tree, rel).map_err(|e| e.to_string())?,
        None => None,
    };
    let env_patterns = loaded.config.env_patterns();
    let key = CacheKey::compute(CacheKeyInput {
        tree_hash: &tree,
        rel_cwd: &repo.rel_cwd,
        command,
        resolved_program: resolved_program.as_ref(),
        env: env_snapshot.clone(),
        env_patterns: &env_patterns,
        scopes: &scopes,
        ignores: &loaded.config.ignore,
        extra_files_hash: extra_files.digest.as_deref(),
        program_content_hash: program_content_hash.as_deref(),
    });
    Ok(RunSnapshot {
        tree,
        unmatched_ignores,
        ignore_checks_capped,
        missing_files: extra_files.missing,
        config: loaded.config,
        config_digests: loaded.digests,
        extra_files_hash: extra_files.digest,
        scopes,
        env_snapshot,
        resolved_program,
        program_content_hash,
        key_context,
        key,
    })
}

enum LockStep {
    Hit {
        entry: CacheEntry,
        key_context: String,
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
        cfg_files.push(crate::config::CONFIG_FILE_NAME);
    }
    if snapshot.config_digests.local.is_some() {
        cfg_files.push(LOCAL_CONFIG_DISPLAY_LABEL);
    }
    if !cfg_files.is_empty() {
        let _ = writeln!(out, "Config:     {}", cfg_files.join(", "));
    }
    let mut warnings = Vec::new();
    if !snapshot.missing_files.is_empty() {
        warnings.push(format_path_list_warning(
            "missing files",
            &snapshot.missing_files,
        ));
    }
    if !snapshot.unmatched_ignores.is_empty() {
        warnings.push(format_str_list_warning(
            "unmatched ignore",
            &snapshot.unmatched_ignores,
        ));
    }
    if snapshot.ignore_checks_capped {
        warnings.push("ignore check capped at 32 rules".to_string());
    }
    if !warnings.is_empty() {
        let _ = writeln!(out, "Warnings:   {}", warnings.join("; "));
    }
    out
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

fn prepare_locked_run(
    store: &CacheStore,
    fresh: bool,
    compute_state: &impl Fn() -> Result<RunSnapshot, String>,
) -> LockStep {
    let mut snapshot = match compute_state() {
        Ok(s) => s,
        Err(err) => {
            return LockStep::Uncached {
                reason: Some(err),
                verbose_only: false,
            };
        }
    };

    for attempt in 0..MAX_KEY_RECOMPUTE_ATTEMPTS {
        // Fast path: serve existing entry without touching the lock.
        if !fresh
            && let LoadOutcome::Hit(entry) =
                store.load_with_status(&snapshot.key, snapshot.config.max_age)
        {
            return LockStep::Hit {
                entry,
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
            let next_snapshot = match compute_state() {
                Ok(s) => s,
                Err(err) => {
                    drop(lock);
                    return LockStep::Uncached {
                        reason: Some(err),
                        verbose_only: false,
                    };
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
            match store.load_with_status(&snapshot.key, snapshot.config.max_age) {
                LoadOutcome::Hit(entry) => {
                    drop(lock);
                    return LockStep::Hit {
                        entry,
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
            snapshot: Box::new(snapshot),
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
    compute_state: &impl Fn() -> Result<RunSnapshot, String>,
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
    let unchanged = after_res.as_ref().is_ok_and(|after| {
        after.key == snapshot.key && after.config_digests == snapshot.config_digests
    });

    if unchanged {
        let entry = CacheEntry::from_run(&snapshot.tree, exit_code, duration, output);
        let last_id = compute_last_pass_id(&repo.rel_cwd, command);
        let salt = generate_record_salt();
        let last_record = build_last_pass_record(snapshot, &salt);
        match store.store_with_last_pass(
            &snapshot.key,
            &entry,
            &last_id,
            &last_record,
            &snapshot.env_snapshot,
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
    after_res: &Result<RunSnapshot, String>,
) -> String {
    let after = match after_res {
        Ok(s) => s,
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
        push_item(crate::config::CONFIG_FILE_NAME);
    }
    if after.config_digests.local != before.config_digests.local {
        push_item(LOCAL_CONFIG_DISPLAY_LABEL);
    }
    if after.extra_files_hash != before.extra_files_hash {
        push_item("configured files");
    }
    if after.scopes != before.scopes {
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
        let _ = writeln!(io::stderr(), "dejatest: running uncached ({reason})");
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
    unmatched_ignores: &[String],
    ignore_checks_capped: bool,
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
    if !unmatched_ignores.is_empty() {
        parts.push(format_str_list_warning(
            "unmatched ignore",
            unmatched_ignores,
        ));
    }
    if ignore_checks_capped {
        parts.push("ignore check capped at 32 rules".to_string());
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

fn format_str_list_warning(prefix: &str, items: &[String]) -> String {
    let shown: Vec<String> = items
        .iter()
        .take(MAX_DIRTY_PATHS_DISPLAYED)
        .map(|s| sanitize_terminal_text(s))
        .collect();
    let mut text = format!("{prefix}: {}", shown.join(", "));
    if items.len() > MAX_DIRTY_PATHS_DISPLAYED {
        let _ = write!(text, " (+{} more)", items.len() - MAX_DIRTY_PATHS_DISPLAYED);
    }
    text
}

fn encode_bounded_history(records: &mut Vec<LastPassRecord>) -> Result<Vec<u8>, CacheError> {
    loop {
        let encoded = serde_json::to_vec(&LastPassHistory {
            records: records.clone(),
        })
        .map_err(|err| CacheError::Io {
            context: "failed to encode last-pass record",
            source: io::Error::new(io::ErrorKind::InvalidData, err),
        })?;
        if u64::try_from(encoded.len()).unwrap_or(u64::MAX) <= MAX_LAST_PASS_BYTES
            || records.len() <= 1
        {
            return Ok(encoded);
        }
        records.pop();
    }
}

fn compute_last_pass_id(rel_cwd: &Path, command: &[OsString]) -> String {
    let mut hasher = Sha256::new();
    update_hash_bytes(&mut hasher, b"dejatest-last-v1");
    update_hash_bytes(&mut hasher, rel_cwd.as_os_str().as_encoded_bytes());
    let cmd_len = u64::try_from(command.len()).expect("len fits in u64");
    hasher.update(cmd_len.to_le_bytes());
    for arg in command {
        update_hash_bytes(&mut hasher, arg.as_encoded_bytes());
    }
    digest_to_hex(hasher.finalize().as_slice())
}

fn build_last_pass_record(snapshot: &RunSnapshot, salt: &str) -> LastPassRecord {
    let (env_hashes, raw_env_digest) = hash_env_with_salt(&snapshot.env_snapshot, salt);

    let env_patterns = snapshot.config.env_patterns();
    let mut pat_hasher = Sha256::new();
    for p in &env_patterns {
        update_hash_bytes(&mut pat_hasher, p.as_bytes());
    }

    let mut scope_hasher = Sha256::new();
    for s in &snapshot.scopes {
        update_hash_bytes(&mut scope_hasher, s.as_os_str().as_encoded_bytes());
    }

    let mut ignore_hasher = Sha256::new();
    for ig in &snapshot.config.ignore {
        ignore_hasher.update([u8::from(ig.negated)]);
        update_hash_bytes(&mut ignore_hasher, ig.pattern.as_bytes());
    }

    let mut prog_hasher = Sha256::new();
    if let Some(p) = &snapshot.resolved_program {
        prog_hasher.update([1u8]);
        update_hash_bytes(
            &mut prog_hasher,
            p.invocation.as_os_str().as_encoded_bytes(),
        );
        update_hash_bytes(&mut prog_hasher, p.canonical.as_os_str().as_encoded_bytes());
        if let Some((size, mtime)) = p.external_stat {
            prog_hasher.update([1u8]);
            prog_hasher.update(size.to_le_bytes());
            prog_hasher.update(mtime.to_le_bytes());
        } else {
            prog_hasher.update([0u8]);
        }
    } else {
        prog_hasher.update([0u8]);
    }

    LastPassRecord {
        tree_hash: snapshot.tree.as_str().to_string(),
        env_salt: salt.to_string(),
        env_hashes,
        env_hashes_omitted: false,
        raw_env_digest,
        env_patterns_digest: digest_to_hex(pat_hasher.finalize().as_slice()),
        scopes_digest: digest_to_hex(scope_hasher.finalize().as_slice()),
        ignores_digest: digest_to_hex(ignore_hasher.finalize().as_slice()),
        extra_files_hash: snapshot.extra_files_hash.clone(),
        program_identity_hash: digest_to_hex(prog_hasher.finalize().as_slice()),
        program_content_hash: snapshot.program_content_hash.clone(),
    }
}

fn hash_env_with_salt(
    env: &[(OsString, Option<OsString>)],
    salt: &str,
) -> (BTreeMap<String, String>, String) {
    let mut env_hashes = BTreeMap::new();
    let mut raw_env_hasher = Sha256::new();
    update_hash_bytes(&mut raw_env_hasher, salt.as_bytes());

    let mut sorted_env: Vec<(&OsString, &Option<OsString>)> =
        env.iter().map(|(k, v)| (k, v)).collect();
    sorted_env.sort_by(|a, b| a.0.as_encoded_bytes().cmp(b.0.as_encoded_bytes()));
    for (name, val) in sorted_env {
        update_hash_bytes(&mut raw_env_hasher, name.as_encoded_bytes());
        if let Some(v) = val {
            raw_env_hasher.update([1u8]);
            update_hash_bytes(&mut raw_env_hasher, v.as_encoded_bytes());
            let clean = sanitize_terminal_text(&name.to_string_lossy());
            let mut val_hasher = Sha256::new();
            update_hash_bytes(&mut val_hasher, salt.as_bytes());
            update_hash_bytes(&mut val_hasher, name.as_encoded_bytes());
            update_hash_bytes(&mut val_hasher, v.as_encoded_bytes());
            env_hashes.insert(clean, digest_to_hex(val_hasher.finalize().as_slice()));
        } else {
            raw_env_hasher.update([0u8]);
        }
    }
    (
        env_hashes,
        digest_to_hex(raw_env_hasher.finalize().as_slice()),
    )
}

fn generate_record_salt() -> String {
    let mut buf = [0u8; 16];
    #[cfg(unix)]
    if File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok()
    {
        return digest_to_hex(&buf);
    }
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(unix_now_ms().to_le_bytes());
    hasher.update(TMP_COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    buf.copy_from_slice(&hasher.finalize()[..16]);
    digest_to_hex(&buf)
}

fn diff_distance_score(prev: &LastPassRecord, cur: &LastPassRecord) -> (u32, usize) {
    let mut score = 0u32;
    if prev.scopes_digest != cur.scopes_digest {
        score += 3;
    }
    if prev.ignores_digest != cur.ignores_digest {
        score += 3;
    }
    let mut changed_env_count = 0usize;
    let env_changed = prev.raw_env_digest != cur.raw_env_digest
        || prev.env_patterns_digest != cur.env_patterns_digest;
    if env_changed {
        // Weight env mismatches above single-tree edits so alternating modes
        // (e.g. plain vs `CI=1`) match their own prior env after a code edit.
        score += 2;
        if prev.env_hashes_omitted {
            changed_env_count = usize::MAX;
        } else {
            let mut keys: BTreeSet<&str> = BTreeSet::new();
            for k in prev.env_hashes.keys().chain(cur.env_hashes.keys()) {
                keys.insert(k.as_str());
            }
            changed_env_count = keys
                .into_iter()
                .filter(|&k| prev.env_hashes.get(k) != cur.env_hashes.get(k))
                .count();
        }
    }
    if prev.tree_hash != cur.tree_hash {
        score += 1;
    }
    if prev.extra_files_hash != cur.extra_files_hash {
        score += 1;
    }
    let content_changed = match (&prev.program_content_hash, &cur.program_content_hash) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    if prev.program_identity_hash != cur.program_identity_hash || content_changed {
        score += 1;
    }
    (score, changed_env_count)
}

fn describe_miss_reason(
    repo: &GitRepo,
    store: &CacheStore,
    command: &[OsString],
    snapshot: &RunSnapshot,
    fresh: bool,
    expired: Option<(u64, Duration)>,
) -> String {
    if fresh {
        return "forced fresh run".to_string();
    }
    if let Some((age_ms, limit)) = expired {
        return format!(
            "expired: {} >= {}",
            format_duration(Duration::from_millis(age_ms)),
            format_duration(limit)
        );
    }
    let last_id = compute_last_pass_id(&repo.rel_cwd, command);
    let history = store.load_last_passes(&last_id);
    if history.is_empty() {
        return "no recorded pass for this command".to_string();
    }
    // Pick the nearest prior pass (lowest score, fewest changed env vars, then newest).
    let (prev, cur) = history
        .into_iter()
        .enumerate()
        .map(|(idx, prev)| {
            let cur = build_last_pass_record(snapshot, &prev.env_salt);
            let (dist, env_diff_count) = diff_distance_score(&prev, &cur);
            (dist, env_diff_count, idx, prev, cur)
        })
        .min_by_key(|(dist, env_diff_count, idx, _, _)| (*dist, *env_diff_count, *idx))
        .map(|(_, _, _, prev, cur)| (prev, cur))
        .expect("history is non-empty");
    let mut reasons: Vec<String> = Vec::new();

    let filters_changed =
        prev.scopes_digest != cur.scopes_digest || prev.ignores_digest != cur.ignores_digest;
    if prev.scopes_digest != cur.scopes_digest {
        reasons.push("scope changed".to_string());
    }
    if prev.ignores_digest != cur.ignores_digest {
        reasons.push("ignore rules changed".to_string());
    }
    if !filters_changed && prev.tree_hash != cur.tree_hash {
        let tree_detail = TreeHash::parse(prev.tree_hash.clone())
            .and_then(|old_tree| {
                repo.diff_tree_paths(&old_tree, &snapshot.tree, MAX_DIRTY_PATHS_DISPLAYED)
                    .ok()
            })
            .filter(|diff| !diff.paths.is_empty())
            .map_or_else(
                || "tree changed".to_string(),
                |diff| {
                    let mut text = format!("tree changed: {}", diff.paths.join(", "));
                    if diff.extra > 0 {
                        let _ = write!(text, " (+{} more)", diff.extra);
                    }
                    text
                },
            );
        reasons.push(tree_detail);
    }

    if let Some(env_reason) = describe_env_diff(&prev, &cur) {
        reasons.push(env_reason);
    }

    if prev.extra_files_hash != cur.extra_files_hash {
        reasons.push("configured files changed".to_string());
    }
    let content_changed = match (&prev.program_content_hash, &cur.program_content_hash) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    if prev.program_identity_hash != cur.program_identity_hash || content_changed {
        reasons.push("executable changed".to_string());
    }

    if reasons.is_empty() {
        "no stored entry (evicted, or removed by a later failed run)".to_string()
    } else {
        reasons.join("; ")
    }
}

fn describe_env_diff(prev: &LastPassRecord, cur: &LastPassRecord) -> Option<String> {
    if prev.raw_env_digest == cur.raw_env_digest
        && prev.env_patterns_digest == cur.env_patterns_digest
    {
        return None;
    }
    let changed: Vec<String> = if prev.env_hashes_omitted {
        Vec::new()
    } else {
        let mut keys: BTreeSet<&str> = BTreeSet::new();
        for k in prev.env_hashes.keys().chain(cur.env_hashes.keys()) {
            keys.insert(k.as_str());
        }
        keys.into_iter()
            .filter(|&k| prev.env_hashes.get(k) != cur.env_hashes.get(k))
            .map(sanitize_terminal_text)
            .collect()
    };
    if !changed.is_empty() {
        let shown: Vec<&str> = changed
            .iter()
            .take(MAX_DIRTY_PATHS_DISPLAYED)
            .map(String::as_str)
            .collect();
        let mut text = format!("env changed: {}", shown.join(", "));
        if changed.len() > MAX_DIRTY_PATHS_DISPLAYED {
            let _ = write!(
                text,
                " (+{} more)",
                changed.len() - MAX_DIRTY_PATHS_DISPLAYED
            );
        }
        Some(text)
    } else if prev.env_patterns_digest != cur.env_patterns_digest {
        Some("env patterns changed".to_string())
    } else {
        Some("env changed".to_string())
    }
}

fn update_hash_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).expect("length fits in u64");
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
}

fn digest_to_hex(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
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

fn is_entry_expired(meta: &EntryMeta, max_age: Option<Duration>, now_unix_ms: u64) -> bool {
    let created_ms = meta
        .created_unix_ms
        .unwrap_or_else(|| meta.created_unix_secs.saturating_mul(1_000));
    max_age.is_some_and(|limit| {
        let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
        now_unix_ms.saturating_sub(created_ms) >= limit_ms
    })
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn unix_now_secs() -> u64 {
    unix_now_ms() / 1_000
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn create_unique_tmp_file_mode(
    tmp_dir: &Path,
    private_mode: bool,
) -> Result<(PathBuf, File), CacheError> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());

    for attempt in 0..1024u32 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = tmp_dir.join(format!("entry-{pid}-{nanos}-{seq}-{attempt}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private_mode;
        match opts.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(CacheError::Io {
                    context: "failed to create temporary cache file",
                    source,
                });
            }
        }
    }

    Err(CacheError::Io {
        context: "failed to allocate temporary cache file",
        source: io::Error::new(io::ErrorKind::AlreadyExists, "exhausted temp file attempts"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::StreamKind;

    fn make_key(ch: char) -> CacheKey {
        let tree = TreeHash::parse(std::iter::repeat_n(ch, 40).collect::<String>()).unwrap();
        CacheKey::compute(CacheKeyInput {
            tree_hash: &tree,
            rel_cwd: Path::new(""),
            command: &[OsString::from("mix"), OsString::from("test")],
            resolved_program: None,
            env: vec![],
            env_patterns: &[],
            scopes: &[],
            ignores: &[],
            extra_files_hash: None,
            program_content_hash: None,
        })
    }

    #[test]
    fn entry_codec_integrity_header_and_lru_pruning() {
        let tree = TreeHash::parse("3fa2c91abcdef0123456789abcdef01234567890").unwrap();
        let mut output = OutputLog::with_max_bytes(1024);
        output.push(StreamKind::Stdout, b"ok\n");
        output.push(StreamKind::Stderr, b"warn\n");
        let mut entry = CacheEntry::from_run(&tree, 0, Duration::from_millis(41_200), output);
        entry.meta.created_unix_secs = 1_000;
        entry.meta.created_unix_ms = Some(1_000_500);

        let encoded = entry.encode().unwrap();
        let decoded = CacheEntry::decode(&encoded).unwrap();
        assert_eq!(decoded.meta, entry.meta);
        assert_eq!(
            decoded.output.as_framed_bytes(),
            entry.output.as_framed_bytes()
        );

        // Truncating right at a frame boundary (e.g. stripping all output) must fail decoding.
        let header_only_len = encoded.len() - entry.output.as_framed_bytes().len();
        assert!(
            CacheEntry::decode(&encoded[..header_only_len]).is_err(),
            "truncated payload at frame boundary must fail integrity check"
        );
        assert!(CacheEntry::decode(b"BAD!").is_err());

        assert_eq!(
            format_cache_header(&entry.meta, 1_240, None),
            "dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0)"
        );
        assert_eq!(
            format_cache_header(&entry.meta, 1_240, Some("env MIX_ENV=test")),
            "dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0; env MIX_ENV=test)"
        );
        assert_key_context_formatting();

        for (max_age, now_ms, expected) in [
            (None, 9_999_000, false),
            (Some(Duration::from_secs(60)), 1_060_499, false),
            (Some(Duration::from_secs(60)), 1_060_500, true),
            (Some(Duration::from_secs(60)), 900_000, false),
        ] {
            assert_eq!(is_entry_expired(&entry.meta, max_age, now_ms), expected);
        }

        // LRU pruning keeps recently loaded entry and respects max_bytes.
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("dejatest-cache-test-{}-{seq}", std::process::id()));
        let k_a = make_key('a');
        let k_b = make_key('b');
        let k_c = make_key('c');

        let store = CacheStore::with_limits(dir.clone(), 2, u64::MAX);
        store.store(&k_a, &entry).unwrap();
        store.store(&k_b, &entry).unwrap();

        // Age both entries, then load `k_a` to bump its mtime above `k_b`.
        let old = SystemTime::now() - Duration::from_secs(60);
        for k in [&k_a, &k_b] {
            OpenOptions::new()
                .write(true)
                .open(store.entry_path(k))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        assert!(
            store.load(&k_a).is_some(),
            "loading k_a refreshes its LRU mtime"
        );

        // An expired load_if_fresh must return None without bumping LRU mtime.
        let kb_mtime_before = fs::metadata(store.entry_path(&k_b))
            .unwrap()
            .modified()
            .unwrap();
        assert!(
            store
                .load_if_fresh(&k_b, Some(Duration::from_secs(1)))
                .is_none()
        );
        assert_eq!(
            fs::metadata(store.entry_path(&k_b))
                .unwrap()
                .modified()
                .unwrap(),
            kb_mtime_before,
            "expired lookup must not refresh LRU mtime"
        );

        // Storing k_c should evict k_b (oldest) and retain k_a and k_c.
        store.store(&k_c, &entry).unwrap();
        assert!(
            store.load(&k_a).is_some(),
            "recently used k_a must survive LRU prune"
        );
        assert!(
            store.load(&k_b).is_none(),
            "least recently used k_b must be evicted"
        );
        assert!(
            store.load(&k_c).is_some(),
            "newly stored k_c must survive prune"
        );

        // Byte-limit store keeps only the newly stored entry when budget fits one entry.
        let tight = CacheStore::with_limits(dir.clone(), 100, encoded.len() as u64);
        tight.store(&k_c, &entry).unwrap();
        assert_eq!(fs::read_dir(tight.entries_dir()).unwrap().count(), 1);

        // Non-zero legacy entries on disk are rejected on load.
        let mut fail_entry = entry.clone();
        fail_entry.meta.exit_code = 7;
        store.store(&k_c, &fail_entry).unwrap();
        assert!(store.load(&k_c).is_none());

        assert_last_pass_bounds_and_pruning(&store, &entry, &k_a, &k_b, &k_c);

        let _ = fs::remove_dir_all(&dir);
    }

    fn assert_last_pass_bounds_and_pruning(
        store: &CacheStore,
        entry: &CacheEntry,
        k_a: &CacheKey,
        k_b: &CacheKey,
        k_c: &CacheKey,
    ) {
        let mut huge_env = BTreeMap::new();
        for i in 0..1_200 {
            huge_env.insert(format!("VAR_{i:04}"), "a".repeat(64));
        }
        let huge_rec = LastPassRecord {
            tree_hash: entry.meta.tree_hash.clone(),
            env_salt: "00112233".into(),
            env_hashes: huge_env,
            env_hashes_omitted: false,
            raw_env_digest: "deadbeef".into(),
            env_patterns_digest: "cafebabe".into(),
            scopes_digest: "1111".into(),
            ignores_digest: "2222".into(),
            extra_files_hash: None,
            program_identity_hash: "3333".into(),
            program_content_hash: None,
        };
        store
            .store_with_last_pass(k_a, entry, "id-a", &huge_rec, &[])
            .unwrap();
        let loaded_huge = store.load_last_passes("id-a");
        assert_eq!(loaded_huge.len(), 1);
        assert!(
            loaded_huge[0].env_hashes_omitted && loaded_huge[0].env_hashes.is_empty(),
            "oversized env_hashes must be omitted on write so record remains readable"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.last_path("id-a"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "last-pass record must use 0600 permissions");
        }

        // Storing 3 distinct last-pass records with max_entries=2 must keep strictly <= 2.
        let small = LastPassRecord {
            env_hashes: BTreeMap::new(),
            ..huge_rec
        };
        store
            .store_with_last_pass(k_b, entry, "id-b", &small, &[])
            .unwrap();
        store
            .store_with_last_pass(k_c, entry, "id-c", &small, &[])
            .unwrap();
        let last_count = fs::read_dir(store.last_dir()).unwrap().count();
        assert!(
            last_count <= 2,
            "last-pass dir must respect max_entries=2, found {last_count}"
        );
        assert_eq!(store.load_last_passes("id-c").len(), 1);
    }

    fn assert_key_context_formatting() {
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
            &["dcos/**".to_string()],
            true,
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
            ctx.contains("missing files: .env.missing")
                && ctx.contains("unmatched ignore: dcos/**")
                && ctx.contains("ignore check capped at 32 rules"),
            "warnings must appear in verbose key context: {ctx}"
        );
        assert_eq!(
            format_key_context(Path::new(""), &[], &[], &[], &[], &[], false),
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
                &[],
                false,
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
                &[],
                false,
            ),
            "env none (1 configured, 1 pattern, 0 matches)"
        );
    }
}
