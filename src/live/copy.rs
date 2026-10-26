//! `diktor live copy`: the transcript tail that was never delivered, put on
//! the clipboard without the daemon.
//!
//! The newest run under `<journal root>/live/` is found by the numeric run
//! stamp in its directory name (`<millis>-<pid>`), not by mtime: the journal
//! is append-only, and a run directory's name is the moment it started.
//! Delivery state stays where the senders keep it (`delivery.json`); copying
//! reads it and never moves the cursor, so a later retry or `live copy` sees
//! the same tail (`../specs/live-mode.md`, use case 5).
use crate::live::delivery;
use std::path::{Path, PathBuf};

/// The newest run directory and its undelivered text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tail {
    pub directory: PathBuf,
    pub text: String,
}

/// `root/live/<stamp>-<pid>` of the latest run, or `None` when no run exists.
pub fn newest_run(root: &Path) -> std::io::Result<Option<PathBuf>> {
    let live = root.join("live");
    let entries = match std::fs::read_dir(&live) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut newest: Option<(u64, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stamp) = name
            .split_once('-')
            .and_then(|(stamp, _)| stamp.parse::<u64>().ok())
        else {
            continue;
        };
        let replace = newest.as_ref().is_none_or(|(seen, seen_name, _)| {
            stamp > *seen || (stamp == *seen && name > seen_name.as_str())
        });
        if replace {
            newest = Some((stamp, name.to_string(), path));
        }
    }
    Ok(newest.map(|(_, _, path)| path))
}

/// Read the newest run's channel files against `delivery.json`. `None` when
/// no run has started yet; `Some` with an empty `text` when everything in it
/// was already delivered.
pub fn newest_tail(root: &Path) -> anyhow::Result<Option<Tail>> {
    let Some(directory) = newest_run(root)
        .map_err(|error| anyhow::anyhow!("{}: {error}", root.join("live").display()))?
    else {
        return Ok(None);
    };
    let text = delivery::undelivered_text(&directory)?;
    Ok(Some(Tail { directory, text }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::journal::{LiveChannel, LiveJournal};
    use std::fs;

    fn fixture(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("diktor-live-copy-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(directory.join("live")).unwrap();
        directory
    }

    fn run(root: &Path, name: &str) -> PathBuf {
        let directory = root.join("live").join(name);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn the_newest_run_is_chosen_by_its_stamp_not_its_name() {
        let root = fixture("newest");
        run(&root, "100-1");
        run(&root, "900-2");
        run(&root, "500-3");
        fs::create_dir_all(root.join("live/not-a-run")).unwrap();
        assert_eq!(newest_run(&root).unwrap().unwrap(), root.join("live/900-2"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_run_is_not_an_error() {
        let root = fixture("empty");
        assert_eq!(newest_run(&root).unwrap(), None);
        assert_eq!(newest_tail(&root).unwrap(), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn it_reads_the_tail_of_the_newest_run_only() {
        let root = fixture("tail");
        LiveJournal::open(&root, "100-1")
            .unwrap()
            .append_text(LiveChannel::Mic, "старое")
            .unwrap();
        let newest = run(&root, "900-2");
        let mut journal = LiveJournal::open(&root, "900-2").unwrap();
        journal.append_text(LiveChannel::Mic, "первое").unwrap();
        journal.append_text(LiveChannel::System, "второе").unwrap();
        let tail = newest_tail(&root).unwrap().unwrap();
        assert_eq!(tail.directory, newest);
        assert_eq!(tail.text, "первое второе");
        fs::remove_dir_all(root).unwrap();
    }
}
