//! Append-only JSONL record of executed commands, readable only by the owner.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::tools::ActionOutcome;

#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    /// Unix seconds.
    pub time: u64,
    /// `do`, `listen` or `daemon`.
    pub source: String,
    pub input: String,
    /// `fast` or `llm`.
    pub router: String,
    pub outcomes: Vec<ActionOutcome>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("history.jsonl")
}

pub fn append(state_dir: &Path, entry: &Entry) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)?;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path(state_dir))?;
    let mut line = serde_json::to_string(entry)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// The newest `limit` entries, oldest first. Unreadable lines are ignored.
pub fn recent(state_dir: &Path, limit: usize) -> Result<Vec<Entry>> {
    let file = match fs::File::open(path(state_dir)) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut entries = VecDeque::new();
    for line in BufReader::new(file).lines() {
        if let Ok(entry) = serde_json::from_str::<Entry>(&line?) {
            entries.push_back(entry);
            if entries.len() > limit {
                entries.pop_front();
            }
        }
    }
    Ok(entries.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::testing::temp_dir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn round_trips_newest_entries_privately() {
        let dir = temp_dir("hist");
        assert!(recent(&dir, 5).unwrap().is_empty());
        for i in 0..3 {
            let entry = Entry {
                time: i,
                source: "do".into(),
                input: format!("command {i}"),
                router: "fast".into(),
                outcomes: Vec::new(),
            };
            append(&dir, &entry).unwrap();
        }
        let got: Vec<u64> = recent(&dir, 2).unwrap().iter().map(|e| e.time).collect();
        assert_eq!(got, [1, 2]);
        let mode = fs::metadata(path(&dir)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
