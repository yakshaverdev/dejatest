use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::git::TreeHash;
use crate::history::{
    LastPassRecord, LastPassWrite, MAX_LAST_PASS_BYTES, decode_last_passes,
    merge_and_encode_history,
};
use crate::key::CacheKey;
use crate::runner::{DEFAULT_MAX_CAPTURE_BYTES, OutputLog, RunError};

const ENTRY_MAGIC: &[u8; 4] = b"DJT1";
const HEADER_PREFIX_LEN: usize = 8; // 4-byte magic + 4-byte metadata length
const MAX_META_BYTES: usize = 64 * 1024;
const MAX_ENTRY_BYTES: u64 =
    (DEFAULT_MAX_CAPTURE_BYTES + MAX_META_BYTES + HEADER_PREFIX_LEN) as u64;
const DEFAULT_MAX_ENTRIES: usize = 500;
const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
const STALE_TMP_AGE: Duration = Duration::from_secs(3_600);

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

pub(crate) enum LoadOutcome {
    Hit(CacheEntry),
    Expired { age_ms: u64, limit: Duration },
    Miss,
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

    pub(crate) fn load_with_status(
        &self,
        key: &CacheKey,
        max_age: Option<Duration>,
    ) -> LoadOutcome {
        self.load_entry_inner(key, max_age, true)
    }

    pub(crate) fn peek_with_status(
        &self,
        key: &CacheKey,
        max_age: Option<Duration>,
    ) -> LoadOutcome {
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

    pub(crate) fn load_last_passes(&self, id: &str) -> Vec<LastPassRecord> {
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
        decode_last_passes(&bytes)
    }

    fn write_last_pass_tmp(&self, lp: &LastPassWrite<'_>) -> Result<TempFileGuard, CacheError> {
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

        let existing = self.load_last_passes(lp.id);
        let encoded = merge_and_encode_history(existing, lp.record, lp.env_snapshot)?;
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

    pub(crate) fn store_with_last_pass(
        &self,
        key: &CacheKey,
        entry: &CacheEntry,
        last_pass: LastPassWrite<'_>,
    ) -> Result<(), CacheError> {
        self.store_inner(key, entry, Some(last_pass))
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
                if let Ok(mut tmp_guard) = self.write_last_pass_tmp(&lp)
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

pub(crate) fn is_entry_expired(
    meta: &EntryMeta,
    max_age: Option<Duration>,
    now_unix_ms: u64,
) -> bool {
    let created_ms = meta
        .created_unix_ms
        .unwrap_or_else(|| meta.created_unix_secs.saturating_mul(1_000));
    max_age.is_some_and(|limit| {
        let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
        now_unix_ms.saturating_sub(created_ms) >= limit_ms
    })
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn unix_now_secs() -> u64 {
    unix_now_ms() / 1_000
}

pub(crate) fn next_tmp_seq() -> u64 {
    TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn update_hash_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).expect("length fits in u64");
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
}

pub(crate) fn digest_to_hex(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    digest_to_hex(Sha256::digest(bytes).as_slice())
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
        let seq = next_tmp_seq();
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
    use std::collections::BTreeMap;
    use std::ffi::OsString;

    use super::*;
    use crate::key::CacheKeyInput;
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
            external_scope_symlinks: &[],
            ignores: &[],
            extra_files_hash: None,
            program_content_hash: None,
        })
    }

    #[test]
    fn entry_codec_integrity_and_lru_pruning() {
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

        for (max_age, now_ms, expected) in [
            (None, 9_999_000, false),
            (Some(Duration::from_secs(60)), 1_060_499, false),
            (Some(Duration::from_secs(60)), 1_060_500, true),
            (Some(Duration::from_secs(60)), 900_000, false),
        ] {
            assert_eq!(is_entry_expired(&entry.meta, max_age, now_ms), expected);
        }

        // LRU pruning keeps recently loaded entry and respects max_bytes.
        let seq = next_tmp_seq();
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
            .store_with_last_pass(
                k_a,
                entry,
                LastPassWrite {
                    id: "id-a",
                    record: &huge_rec,
                    env_snapshot: &[],
                },
            )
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
            .store_with_last_pass(
                k_b,
                entry,
                LastPassWrite {
                    id: "id-b",
                    record: &small,
                    env_snapshot: &[],
                },
            )
            .unwrap();
        store
            .store_with_last_pass(
                k_c,
                entry,
                LastPassWrite {
                    id: "id-c",
                    record: &small,
                    env_snapshot: &[],
                },
            )
            .unwrap();
        let last_count = fs::read_dir(store.last_dir()).unwrap().count();
        assert!(
            last_count <= 2,
            "last-pass dir must respect max_entries=2, found {last_count}"
        );
        assert_eq!(store.load_last_passes("id-c").len(), 1);
    }
}
