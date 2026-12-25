use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cache::RunSnapshot;
use crate::explain::{MAX_DIRTY_PATHS_DISPLAYED, format_duration};
use crate::git::{GitRepo, TreeHash, sanitize_terminal_text};
use crate::store::{
    CacheError, CacheStore, digest_to_hex, next_tmp_seq, unix_now_ms, update_hash_bytes,
};

pub(crate) const MAX_LAST_PASS_BYTES: u64 = 64 * 1024;
const MAX_LAST_PASS_HISTORY: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct LastPassRecord {
    pub(crate) tree_hash: String,
    /// Per-record random salt mixed into `env_hashes` and `raw_env_digest`.
    pub(crate) env_salt: String,
    /// Salted SHA-256 digests of set env values keyed by sanitized var name
    /// (omitted when the map would exceed `MAX_LAST_PASS_BYTES`).
    #[serde(default)]
    pub(crate) env_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) env_hashes_omitted: bool,
    pub(crate) raw_env_digest: String,
    pub(crate) env_patterns_digest: String,
    pub(crate) scopes_digest: String,
    pub(crate) ignores_digest: String,
    pub(crate) extra_files_hash: Option<String>,
    pub(crate) program_identity_hash: String,
    pub(crate) program_content_hash: Option<String>,
    #[serde(default)]
    pub(crate) remote_tag: Option<String>,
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

pub(crate) struct LastPassWrite<'a> {
    pub(crate) id: &'a str,
    pub(crate) record: &'a LastPassRecord,
    pub(crate) env_snapshot: &'a [(OsString, Option<OsString>)],
}

pub(crate) fn decode_last_passes(bytes: &[u8]) -> Vec<LastPassRecord> {
    match serde_json::from_slice::<StoredLastPass>(bytes) {
        Ok(StoredLastPass::History(h)) => h.records,
        Ok(StoredLastPass::Single(r)) => vec![*r],
        Err(_) => Vec::new(),
    }
}

pub(crate) fn merge_and_encode_history(
    existing_records: Vec<LastPassRecord>,
    record: &LastPassRecord,
    env_snapshot: &[(OsString, Option<OsString>)],
) -> Result<Vec<u8>, CacheError> {
    let mut records = Vec::with_capacity(MAX_LAST_PASS_HISTORY);
    records.push(record.clone());
    for existing in existing_records {
        if records.len() >= MAX_LAST_PASS_HISTORY {
            break;
        }
        let same_non_env = existing.tree_hash == record.tree_hash
            && existing.scopes_digest == record.scopes_digest
            && existing.ignores_digest == record.ignores_digest
            && existing.env_patterns_digest == record.env_patterns_digest
            && existing.extra_files_hash == record.extra_files_hash
            && existing.program_identity_hash == record.program_identity_hash
            && existing.program_content_hash == record.program_content_hash
            && existing.remote_tag == record.remote_tag;
        if same_non_env {
            let (_, cur_under_existing_salt) = hash_env_with_salt(env_snapshot, &existing.env_salt);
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
    Ok(encoded)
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

pub(crate) fn compute_last_pass_id(rel_cwd: &Path, command: &[OsString]) -> String {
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

pub(crate) fn build_last_pass_record(snapshot: &RunSnapshot, salt: &str) -> LastPassRecord {
    let (env_hashes, raw_env_digest) = hash_env_with_salt(&snapshot.env_snapshot, salt);

    let env_patterns = snapshot.effective.env_patterns();
    let mut pat_hasher = Sha256::new();
    for p in &env_patterns {
        update_hash_bytes(&mut pat_hasher, p.as_bytes());
    }

    let mut scope_hasher = Sha256::new();
    for s in &snapshot.scopes {
        update_hash_bytes(&mut scope_hasher, s.as_os_str().as_encoded_bytes());
    }
    for (link, target) in &snapshot.external_scope_symlinks {
        update_hash_bytes(&mut scope_hasher, link.as_os_str().as_encoded_bytes());
        update_hash_bytes(&mut scope_hasher, target.as_os_str().as_encoded_bytes());
    }

    let mut ignore_hasher = Sha256::new();
    for ig in &snapshot.effective.ignore {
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
        if let Some(stat) = p.external_stat {
            prog_hasher.update([1u8]);
            prog_hasher.update(stat.len.to_le_bytes());
            prog_hasher.update(stat.mtime_nanos.to_le_bytes());
            prog_hasher.update(stat.ctime_nanos.to_le_bytes());
            prog_hasher.update(stat.ino.to_le_bytes());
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
        remote_tag: snapshot.remote_tag.clone(),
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

pub(crate) fn generate_record_salt() -> String {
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
    hasher.update(next_tmp_seq().to_le_bytes());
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
    if prev.remote_tag != cur.remote_tag {
        score += 2;
    }
    (score, changed_env_count)
}

pub(crate) fn describe_miss_reason(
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
    if prev.remote_tag != cur.remote_tag {
        reasons.push("remote tag changed".to_string());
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
