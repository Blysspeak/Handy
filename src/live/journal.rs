//! The live transcript journal: append-only JSONL, one file per channel in a
//! per-run directory, `<root>/live/<run>/mic.jsonl` and `system.jsonl`.
//!
//! This is the single durable record of live mode (ADR-0001). Each record is
//! one JSON object on its own line, and a record is flushed and synced before
//! it can become eligible for delivery.
//!
//! Crash safety: the whole line (record plus `\n`) is written in one call, so
//! a crash leaves at most a truncated *last* line. [`read`] accepts records up
//! to that point and drops the unparseable tail instead of failing the whole
//! file. A malformed line anywhere else is still an error, because appending
//! never rewrites earlier lines.
//!
//! Rotation is deferred by the spec, so every record of this slice carries
//! `segment: 0`. Retention is **not implemented yet**: nothing here deletes
//! old runs under `<root>/live`. The live runner appends one `text` record per
//! finalized segment and one `gap` per captured loss.
#![cfg_attr(not(test), allow(dead_code))]
use crate::journal::now_ms;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The two live tracks. The value is also the journal file stem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveChannel {
    Mic,
    System,
}

impl LiveChannel {
    pub const ALL: [Self; 2] = [Self::Mic, Self::System];

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Mic => "mic.jsonl",
            Self::System => "system.jsonl",
        }
    }

    /// Position in the run's two-track arrays.
    pub fn index(self) -> usize {
        match self {
            Self::Mic => 0,
            Self::System => 1,
        }
    }
}

/// `text` is transcript; `gap` marks captured loss (system audio lost or a
/// consumer backlog) and is never delivered as speech.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordKind {
    Text,
    Gap,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveJournalRecord {
    /// Global to the run and monotonic across both channel files, so a reader
    /// can merge them.
    pub seq: u64,
    /// Milliseconds since the Unix epoch.
    pub ts: i64,
    pub run: String,
    pub channel: LiveChannel,
    pub kind: RecordKind,
    /// Transcript text, or the reason of a `gap`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Rotation index; always 0 until a rotation policy is selected.
    #[serde(default)]
    pub segment: u32,
}

pub struct LiveJournal {
    directory: PathBuf,
    run: String,
    seq: u64,
    files: BTreeMap<LiveChannel, File>,
}

impl LiveJournal {
    /// Create `<root>/live/<run>/`; the channel files appear on first append.
    /// Reopening an existing run resumes `seq` after the durable records, so
    /// `seq` stays monotonic across a restart.
    pub fn open(root: &Path, run: &str) -> anyhow::Result<Self> {
        let directory = root.join("live").join(run);
        std::fs::create_dir_all(&directory)
            .map_err(|error| anyhow::anyhow!("live journal {}: {error}", directory.display()))?;
        let mut seq = 0;
        for channel in [LiveChannel::Mic, LiveChannel::System] {
            let path = directory.join(channel.file_name());
            if !path.exists() {
                continue;
            }
            seq = seq.max(
                read(&path)?
                    .into_iter()
                    .map(|record| record.seq)
                    .max()
                    .unwrap_or(0),
            );
        }
        Ok(Self {
            directory,
            run: run.to_string(),
            seq,
            files: BTreeMap::new(),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn append_text(
        &mut self,
        channel: LiveChannel,
        text: &str,
    ) -> anyhow::Result<LiveJournalRecord> {
        self.append(channel, RecordKind::Text, Some(text))
    }

    pub fn append_gap(
        &mut self,
        channel: LiveChannel,
        reason: &str,
    ) -> anyhow::Result<LiveJournalRecord> {
        self.append(channel, RecordKind::Gap, Some(reason))
    }

    fn append(
        &mut self,
        channel: LiveChannel,
        kind: RecordKind,
        text: Option<&str>,
    ) -> anyhow::Result<LiveJournalRecord> {
        let record = LiveJournalRecord {
            seq: self.seq + 1,
            ts: now_ms(),
            run: self.run.clone(),
            channel,
            kind,
            text: text.map(str::to_string),
            segment: 0,
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        if !self.files.contains_key(&channel) {
            let path = self.directory.join(channel.file_name());
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
            self.files.insert(channel, file);
        }
        let file = self
            .files
            .get_mut(&channel)
            .ok_or_else(|| anyhow::anyhow!("journal file for {channel:?} missing"))?;
        // One write for the record and its newline, then sync: the reader
        // sees a complete line or a truncated tail it can drop.
        file.write_all(&line)?;
        file.flush()?;
        file.sync_data()?;
        self.seq = record.seq;
        Ok(record)
    }
}

/// Read one channel file. A truncated final line (a crash mid-write) is
/// dropped; other malformed lines are errors.
pub fn read(path: &Path) -> anyhow::Result<Vec<LiveJournalRecord>> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len().saturating_sub(1);
    let mut records = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<LiveJournalRecord>(line) {
            Ok(record) => records.push(record),
            // An append-only file can only be cut at the end.
            Err(_) if index == last => break,
            Err(error) => return Err(anyhow::anyhow!("{}: {error}", path.display())),
        }
    }
    Ok(records)
}

/// Read one channel of an existing run directory.
pub fn read_channel(
    directory: &Path,
    channel: LiveChannel,
) -> anyhow::Result<Vec<LiveJournalRecord>> {
    read(&directory.join(channel.file_name()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("diktor-live-journal-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        directory
    }

    #[test]
    fn appends_two_channels_in_one_run() {
        let root = fixture("append");
        let run = "1792994851456-42";
        let mut journal = LiveJournal::open(&root, run).unwrap();
        let first = journal.append_text(LiveChannel::Mic, "привет").unwrap();
        journal
            .append_text(LiveChannel::System, "как дела")
            .unwrap();
        let last = journal.append_text(LiveChannel::Mic, "мир").unwrap();
        assert_eq!((first.seq, last.seq), (1, 3));
        assert_eq!(first.segment, 0);

        let directory = journal.directory().to_path_buf();
        let mic = read_channel(&directory, LiveChannel::Mic).unwrap();
        let system = read_channel(&directory, LiveChannel::System).unwrap();
        assert_eq!(mic.len(), 2);
        assert_eq!(system.len(), 1);
        assert_eq!(mic[0].text.as_deref(), Some("привет"));
        assert_eq!(mic[1].seq, 3);
        assert_eq!(system[0].kind, RecordKind::Text);
        assert_eq!(system[0].channel, LiveChannel::System);
        assert_eq!(system[0].run, run);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reopening_does_not_truncate() {
        let root = fixture("reopen");
        let run = "1792994851456-43";
        LiveJournal::open(&root, run)
            .unwrap()
            .append_text(LiveChannel::Mic, "первый")
            .unwrap();
        // A new run would use a new directory; reopening the same one is the
        // restart case.
        let mut journal = LiveJournal::open(&root, run).unwrap();
        let directory = journal.directory().to_path_buf();
        journal.append_text(LiveChannel::Mic, "второй").unwrap();
        let records = read_channel(&directory, LiveChannel::Mic).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].text.as_deref(), Some("первый"));
        assert_eq!(records[1].seq, 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_truncated_final_line_does_not_break_reading() {
        let root = fixture("truncated");
        let run = "1792994851456-44";
        let mut journal = LiveJournal::open(&root, run).unwrap();
        journal
            .append_gap(LiveChannel::System, "sink_lost")
            .unwrap();
        journal
            .append_text(LiveChannel::Mic, "целая строка")
            .unwrap();
        let path = journal.directory().join(LiveChannel::System.file_name());
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"seq":3,"ts":1,"run":"#).unwrap();
        drop(file);

        let records = read(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, RecordKind::Gap);
        assert_eq!(records[0].text.as_deref(), Some("sink_lost"));
        fs::remove_dir_all(root).unwrap();
    }
}
