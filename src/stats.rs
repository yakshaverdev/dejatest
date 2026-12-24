use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::cache::{RunOutcome, format_duration};

const MAX_COMMAND_DISPLAY_CHARS: usize = 256;
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
const MAX_DISPLAY_COMMANDS: usize = 15;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventOutcome {
    Hit,
    Miss,
    Fresh,
    Failed,
    Dirty,
    Interrupted,
    Truncated,
    Uncached,
}

impl From<RunOutcome> for EventOutcome {
    fn from(outcome: RunOutcome) -> Self {
        match outcome {
            RunOutcome::Hit => Self::Hit,
            RunOutcome::MissStored => Self::Miss,
            RunOutcome::FreshStored => Self::Fresh,
            RunOutcome::Failed => Self::Failed,
            RunOutcome::DirtyTree => Self::Dirty,
            RunOutcome::Interrupted => Self::Interrupted,
            RunOutcome::Truncated => Self::Truncated,
            RunOutcome::Uncached => Self::Uncached,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunEvent {
    pub ts_unix_secs: u64,
    pub outcome: EventOutcome,
    pub command: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub saved_ms: u64,
}

impl RunEvent {
    #[must_use]
    pub fn new(
        outcome: RunOutcome,
        command: &[OsString],
        exit_code: i32,
        duration: Duration,
        saved: Duration,
    ) -> Self {
        Self {
            ts_unix_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            outcome: outcome.into(),
            command: format_command_label(command),
            exit_code,
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            saved_ms: u64::try_from(saved.as_millis()).unwrap_or(u64::MAX),
        }
    }
}

struct TmpCleanup {
    path: PathBuf,
    armed: bool,
}

impl Drop for TmpCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Append-only JSONL event log living at `<git-common-dir>/dejatest/events.jsonl`.
#[derive(Debug, Clone)]
pub struct EventLog {
    root: PathBuf,
    max_bytes: u64,
}

impl EventLog {
    #[must_use]
    pub fn for_common_dir(common_dir: &Path) -> Self {
        Self::with_max_bytes(common_dir.join("dejatest"), MAX_LOG_BYTES)
    }

    #[must_use]
    pub fn with_max_bytes(root: PathBuf, max_bytes: u64) -> Self {
        Self { root, max_bytes }
    }

    fn log_path(&self) -> PathBuf {
        self.root.join("events.jsonl")
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join("locks").join("events.lock")
    }

    pub fn append(&self, event: &RunEvent) -> io::Result<()> {
        fs::create_dir_all(self.root.join("locks"))?;
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())?;
        lock_file.lock()?;

        let path = self.log_path();
        let mut line = Vec::new();
        if needs_leading_newline(&path) {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, event)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        line.push(b'\n');

        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(&line)?;
        file.flush()?;
        drop(file);

        if let Ok(meta) = fs::metadata(&path)
            && meta.len() > self.max_bytes
        {
            let _ = self.trim_locked(&path);
        }
        Ok(())
    }

    pub fn read_all(&self) -> io::Result<Vec<RunEvent>> {
        let path = self.log_path();
        let max_read = self.max_bytes.saturating_mul(2).max(64 * 1024);
        let raw = match read_bounded_tail(&path, max_read) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };

        let mut events = Vec::new();
        for line in raw.split(|&b| b == b'\n') {
            let trimmed = line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_slice::<RunEvent>(trimmed) {
                events.push(ev);
            }
        }
        Ok(events)
    }

    fn trim_locked(&self, path: &Path) -> io::Result<()> {
        let max_read = self.max_bytes.saturating_mul(2).max(64 * 1024);
        let raw = read_bounded_tail(path, max_read)?;
        let target_bytes = usize::try_from((self.max_bytes / 2).max(1)).unwrap_or(usize::MAX);

        // Keep the newest lines that fit within `target_bytes` (always keeping
        // at least the final valid line so a newly appended event is preserved).
        let lines: Vec<&[u8]> = raw
            .split(|&b| b == b'\n')
            .map(<[u8]>::trim_ascii)
            .filter(|l| !l.is_empty())
            .collect();

        let mut kept_rev: Vec<&[u8]> = Vec::new();
        let mut kept_bytes = 0usize;
        for &line in lines.iter().rev() {
            let line_len = line.len() + 1;
            if !kept_rev.is_empty() && kept_bytes.saturating_add(line_len) > target_bytes {
                break;
            }
            kept_rev.push(line);
            kept_bytes = kept_bytes.saturating_add(line_len);
        }

        let mut trimmed = Vec::with_capacity(kept_bytes);
        for line in kept_rev.into_iter().rev() {
            trimmed.extend_from_slice(line);
            trimmed.push(b'\n');
        }

        let tmp_dir = self.root.join("tmp");
        fs::create_dir_all(&tmp_dir)?;
        let tmp = tmp_dir.join(format!("events-trim-{}.tmp", std::process::id()));
        let mut guard = TmpCleanup {
            path: tmp.clone(),
            armed: true,
        };
        fs::write(&tmp, &trimmed)?;
        fs::rename(&tmp, path)?;
        guard.armed = false;
        Ok(())
    }
}

fn needs_leading_newline(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    if len == 0 {
        return false;
    }
    if file.seek(SeekFrom::End(-1)).is_err() {
        return false;
    }
    let mut last = [0u8; 1];
    file.read_exact(&mut last).is_ok() && last[0] != b'\n'
}

fn read_bounded_tail(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let truncated_head = len > max_bytes;
    if truncated_head {
        file.seek(SeekFrom::Start(len - max_bytes))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    if truncated_head && let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        buf.drain(..=pos);
    }
    Ok(buf)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStats {
    pub command: String,
    pub hits: u64,
    pub total: u64,
    pub saved_ms: u64,
    pub real_runs: u64,
    pub real_total_ms: u64,
    pub last_real_ms: Option<u64>,
}

impl CommandStats {
    #[must_use]
    pub fn avg_real_ms(&self) -> Option<u64> {
        self.real_total_ms.checked_div(self.real_runs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsSummary {
    pub total_runs: u64,
    pub hits: u64,
    pub misses: u64,
    pub fresh: u64,
    pub failed: u64,
    pub dirty: u64,
    pub interrupted: u64,
    pub truncated: u64,
    pub uncached: u64,
    pub saved_ms: u64,
    pub spent_ms: u64,
    pub commands: Vec<CommandStats>,
}

impl StatsSummary {
    #[must_use]
    pub fn from_events(events: &[RunEvent]) -> Self {
        let mut total_runs = 0u64;
        let mut hits = 0u64;
        let mut misses = 0u64;
        let mut fresh = 0u64;
        let mut failed = 0u64;
        let mut dirty = 0u64;
        let mut interrupted = 0u64;
        let mut truncated = 0u64;
        let mut uncached = 0u64;
        let mut saved_ms = 0u64;
        let mut spent_ms = 0u64;
        let mut by_cmd: BTreeMap<String, CommandStats> = BTreeMap::new();

        for ev in events {
            total_runs += 1;
            let entry = by_cmd
                .entry(ev.command.clone())
                .or_insert_with(|| CommandStats {
                    command: ev.command.clone(),
                    hits: 0,
                    total: 0,
                    saved_ms: 0,
                    real_runs: 0,
                    real_total_ms: 0,
                    last_real_ms: None,
                });
            entry.total += 1;

            if ev.outcome == EventOutcome::Hit {
                hits += 1;
                saved_ms = saved_ms.saturating_add(ev.saved_ms);
                entry.hits += 1;
                entry.saved_ms = entry.saved_ms.saturating_add(ev.saved_ms);
            } else {
                misses += 1;
                spent_ms = spent_ms.saturating_add(ev.duration_ms);
                // Exclude failed and interrupted runs from Avg/Last so fast failures
                // or Ctrl-C don't skew passing suite timing.
                if !matches!(ev.outcome, EventOutcome::Interrupted | EventOutcome::Failed) {
                    entry.real_runs += 1;
                    entry.real_total_ms = entry.real_total_ms.saturating_add(ev.duration_ms);
                    entry.last_real_ms = Some(ev.duration_ms);
                }
                match ev.outcome {
                    EventOutcome::Fresh => fresh += 1,
                    EventOutcome::Failed => failed += 1,
                    EventOutcome::Dirty => dirty += 1,
                    EventOutcome::Interrupted => interrupted += 1,
                    EventOutcome::Truncated => truncated += 1,
                    EventOutcome::Uncached => uncached += 1,
                    EventOutcome::Hit | EventOutcome::Miss => {}
                }
            }
        }

        let mut commands: Vec<CommandStats> = by_cmd.into_values().collect();
        commands.sort_by(|a, b| {
            b.total
                .cmp(&a.total)
                .then_with(|| a.command.cmp(&b.command))
        });

        Self {
            total_runs,
            hits,
            misses,
            fresh,
            failed,
            dirty,
            interrupted,
            truncated,
            uncached,
            saved_ms,
            spent_ms,
            commands,
        }
    }

    #[must_use]
    pub fn render(&self) -> String {
        if self.total_runs == 0 {
            return "No runs recorded for this repository yet.\n".to_string();
        }

        let mut out = String::new();
        let rate = hit_rate_pct(self.hits, self.total_runs);
        let _ = writeln!(
            out,
            "Runs:       {} ({} hits, {} misses, {rate:.1}% hit rate)",
            self.total_runs, self.hits, self.misses
        );
        let _ = writeln!(
            out,
            "Time saved: {} ({} spent on real runs)",
            format_duration(Duration::from_millis(self.saved_ms)),
            format_duration(Duration::from_millis(self.spent_ms))
        );

        let notes: Vec<String> = [
            (self.failed, "failed"),
            (self.dirty, "dirty"),
            (self.interrupted, "interrupted"),
            (self.truncated, "truncated"),
            (self.fresh, "fresh"),
            (self.uncached, "uncached"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, label)| format!("{n} {label}"))
        .collect();
        if !notes.is_empty() {
            let _ = writeln!(out, "Notes:      {}", notes.join(", "));
        }

        let _ = writeln!(out);
        let shown = self.commands.len().min(MAX_DISPLAY_COMMANDS);
        let cmd_width = self.commands[..shown]
            .iter()
            .map(|c| truncate_for_table(&c.command, 44).chars().count())
            .max()
            .unwrap_or(7)
            .max(7);
        let hits_width = self.commands[..shown]
            .iter()
            .map(|c| format!("{}/{}", c.hits, c.total).len())
            .max()
            .unwrap_or(7)
            .max(7);

        let _ = writeln!(
            out,
            "{:<cmd_width$}  {:>hits_width$}  {:>6}  {:>8}  {:>7}  {:>7}",
            "Command", "Hits", "Rate", "Saved", "Avg", "Last"
        );
        for cmd in &self.commands[..shown] {
            let label = truncate_for_table(&cmd.command, 44);
            let hits_col = format!("{}/{}", cmd.hits, cmd.total);
            let rate_col = format!("{:.1}%", hit_rate_pct(cmd.hits, cmd.total));
            let saved_col = format_duration(Duration::from_millis(cmd.saved_ms));
            let avg_col = cmd.avg_real_ms().map_or_else(
                || "-".into(),
                |ms| format_duration(Duration::from_millis(ms)),
            );
            let last_col = cmd.last_real_ms.map_or_else(
                || "-".into(),
                |ms| format_duration(Duration::from_millis(ms)),
            );
            let _ = writeln!(
                out,
                "{label:<cmd_width$}  {hits_col:>hits_width$}  {rate_col:>6}  {saved_col:>8}  {avg_col:>7}  {last_col:>7}"
            );
        }
        if self.commands.len() > shown {
            let _ = writeln!(out, "... and {} more commands", self.commands.len() - shown);
        }
        out
    }
}

fn format_command_label(command: &[OsString]) -> String {
    let mut joined = String::new();
    for (idx, arg) in command.iter().enumerate() {
        if idx > 0 {
            joined.push(' ');
        }
        let clean: String = arg
            .to_string_lossy()
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let needs_quote = clean.is_empty() || clean.chars().any(|c| c.is_whitespace() || c == '\'');
        if needs_quote {
            joined.push('\'');
            for ch in clean.chars() {
                if ch == '\'' {
                    joined.push_str("'\\''");
                } else {
                    joined.push(ch);
                }
            }
            joined.push('\'');
        } else {
            joined.push_str(&clean);
        }
    }
    truncate_for_table(&joined, MAX_COMMAND_DISPLAY_CHARS)
}

fn truncate_for_table(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{prefix}...")
}

#[allow(clippy::cast_precision_loss)]
fn hit_rate_pct(hits: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (hits as f64 / total as f64) * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_event(outcome: RunOutcome, args: &[&str], dur_ms: u64, saved_ms: u64) -> RunEvent {
        let cmd: Vec<OsString> = args.iter().map(OsString::from).collect();
        RunEvent::new(
            outcome,
            &cmd,
            0,
            Duration::from_millis(dur_ms),
            Duration::from_millis(saved_ms),
        )
    }

    #[test]
    fn stats_aggregation_resilience_sanitization_and_trimming() {
        assert_eq!(
            StatsSummary::from_events(&[]).render(),
            "No runs recorded for this repository yet.\n"
        );

        let dir = std::env::temp_dir().join(format!("dejatest-stats-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log = EventLog::with_max_bytes(dir.clone(), 1024 * 1024);

        let events = [
            mk_event(RunOutcome::MissStored, &["mix", "test"], 10_000, 0),
            mk_event(RunOutcome::Hit, &["mix", "test"], 0, 10_000),
            mk_event(RunOutcome::DirtyTree, &["mix", "test"], 20_000, 0),
            mk_event(RunOutcome::Failed, &["mix", "test"], 100, 0),
            mk_event(RunOutcome::Interrupted, &["mix", "test"], 200, 0),
            mk_event(RunOutcome::MissStored, &["echo", "a b\x1b[31m"], 2_000, 0),
            mk_event(RunOutcome::MissStored, &["echo", "a", "b"], 2_000, 0),
        ];
        for ev in &events[..5] {
            log.append(ev).unwrap();
        }
        // Inject invalid UTF-8 and a torn trailing line (no newline); next append must recover.
        let mut raw = OpenOptions::new()
            .append(true)
            .open(log.log_path())
            .unwrap();
        raw.write_all(b"\xc3\n{partial-torn-line").unwrap();
        drop(raw);
        for ev in &events[5..] {
            log.append(ev).unwrap();
        }

        let loaded = log.read_all().unwrap();
        assert_eq!(
            loaded.len(),
            7,
            "corrupt lines skipped without losing next event"
        );

        let summary = StatsSummary::from_events(&loaded);
        assert_eq!(
            summary.commands.len(),
            3,
            "distinct arg boundaries must not merge"
        );
        assert!(!summary.commands.iter().any(|c| c.command.contains('\x1b')));

        let mix = summary
            .commands
            .iter()
            .find(|c| c.command == "mix test")
            .unwrap();
        assert_eq!(
            mix.avg_real_ms(),
            Some(15_000),
            "failed and interrupted runs must not skew avg"
        );
        assert_eq!(
            mix.last_real_ms,
            Some(20_000),
            "failed and interrupted runs must not overwrite last"
        );

        let rendered = summary.render();
        assert!(rendered.contains("7 (1 hits, 6 misses"), "{rendered}");
        assert!(
            rendered.contains("1 failed, 1 dirty, 1 interrupted"),
            "{rendered}"
        );

        // Trimming drops oldest lines, keeps the newest event, and stays within max_bytes.
        let newest = mk_event(RunOutcome::FreshStored, &["newest-cmd"], 1_000, 0);
        let tight = EventLog::with_max_bytes(dir.clone(), 450);
        tight.append(&newest).unwrap();
        let after_trim = tight.read_all().unwrap();
        assert_eq!(
            after_trim.last().map(|e| e.command.as_str()),
            Some("newest-cmd")
        );
        assert!(fs::metadata(tight.log_path()).unwrap().len() <= 450);

        let _ = fs::remove_dir_all(&dir);
    }
}
