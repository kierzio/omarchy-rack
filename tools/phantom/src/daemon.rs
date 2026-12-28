//! Long-running watcher for external triggers.
//!
//! Sources:
//! * the trigger file `$XDG_RUNTIME_DIR/phantom/trigger`, one command per line;
//! * optionally, journal lines tagged `phantom-trigger`;
//! * optionally, new Superwhisper dictations that start with the wake word.
//!
//! Anything queued before the daemon started is discarded.

use std::fs::{self, File, TryLockError};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::history;
use crate::system::Config;
use crate::voice::{Dictation, Voice, after_wake_word};

pub const TRIGGER_TAG: &str = "phantom-trigger";
const MAX_TRIGGER_BYTES: u64 = 4096;

pub struct Options {
    pub dictation: bool,
    pub journal: bool,
    pub wake_word: String,
}

/// Consume the trigger file, returning its command lines.
pub fn take_triggers(dir: &Path) -> Result<Vec<String>> {
    let trigger = dir.join("trigger");
    let claimed = dir.join("trigger.processing");
    // Renaming first means lines written from now on go to a fresh file.
    if fs::rename(&trigger, &claimed).is_err() {
        return Ok(Vec::new());
    }
    // Refuse FIFOs and other special files, which would block the loop.
    let text = if fs::symlink_metadata(&claimed)?.is_file() {
        let mut bytes = Vec::new();
        File::open(&claimed)?
            .take(MAX_TRIGGER_BYTES)
            .read_to_end(&mut bytes)?;
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        String::new()
    };
    fs::remove_file(&claimed)?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Accepts each dictation at most once, and only if recorded after start-up.
pub struct DictationGate {
    seen: (i64, i64),
}

impl DictationGate {
    pub fn new(start: i64, current: Option<&Dictation>) -> Self {
        Self {
            seen: current.map_or((start, 0), |d| d.id.max((start, 0))),
        }
    }

    pub fn admit<'a>(&mut self, dictation: &'a Dictation, wake: &str) -> Option<&'a str> {
        // Older entries can resurface when history is deleted.
        if dictation.id <= self.seen {
            return None;
        }
        self.seen = dictation.id;
        after_wake_word(&dictation.text, wake)
    }
}

struct Journal {
    child: Child,
    lines: Receiver<String>,
}

impl Journal {
    fn follow(config: &Config) -> Result<Self> {
        let uid = fs::metadata("/proc/self")?.uid();
        let mut child = Command::new(&config.journalctl)
            .args(["--follow", "--lines=0", "--output=cat", "--quiet"])
            .arg(format!("SYSLOG_IDENTIFIER={TRIGGER_TAG}"))
            .arg(format!("_UID={uid}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("cannot start journalctl")?;
        let stdout = child.stdout.take().context("journalctl has no stdout")?;
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, lines })
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn runtime_dir(config: &Config) -> Result<PathBuf> {
    let dir = config.runtime_dir.join("phantom");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir)
}

/// Watch forever, passing each command to `handle`.
pub fn watch(config: &Config, options: &Options, mut handle: impl FnMut(&str)) -> Result<()> {
    let dir = runtime_dir(config)?;
    let lock = File::create(dir.join("daemon.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!("another phantom daemon is already running"),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    let _ = take_triggers(&dir)?;

    let mut journal = options
        .journal
        .then(|| Journal::follow(config))
        .transpose()?;
    let voice = Voice {
        config,
        transcript_wait: Duration::from_secs(30),
    };
    let started = i64::try_from(history::now())?;
    let mut gate = DictationGate::new(started, voice.read().ok().flatten().as_ref());
    let mut next_read = Instant::now();
    let mut read_failed = false;

    eprintln!("phantom daemon: watching {}", dir.join("trigger").display());
    loop {
        for command in take_triggers(&dir)? {
            handle(&command);
        }
        if let Some(j) = &mut journal {
            for command in j.lines.try_iter() {
                handle(&command);
            }
            if let Some(status) = j.child.try_wait()? {
                bail!("journalctl exited ({status})");
            }
        }
        if options.dictation && Instant::now() >= next_read {
            next_read = Instant::now() + Duration::from_millis(500);
            match voice.read() {
                Ok(Some(d)) => {
                    read_failed = false;
                    if let Some(command) = gate.admit(&d, &options.wake_word) {
                        handle(command);
                    }
                }
                Ok(None) => read_failed = false,
                Err(e) if !read_failed => {
                    eprintln!("phantom daemon: cannot read dictation: {e:#}");
                    read_failed = true;
                }
                Err(_) => {}
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::testing::temp_dir;

    #[test]
    fn triggers_are_consumed_once() {
        let dir = temp_dir("trig");
        fs::write(dir.join("trigger"), "mute\n\n  skip track \n").unwrap();
        assert_eq!(take_triggers(&dir).unwrap(), ["mute", "skip track"]);
        assert!(take_triggers(&dir).unwrap().is_empty());
    }

    #[test]
    fn dictation_gate_blocks_old_repeated_and_unaddressed_speech() {
        let d = |time, text: &str| Dictation {
            id: (time, 1),
            text: text.into(),
        };
        let mut gate = DictationGate::new(100, Some(&d(90, "phantom mute")));
        assert_eq!(gate.admit(&d(90, "phantom mute"), "phantom"), None);
        assert_eq!(gate.admit(&d(95, "phantom mute"), "phantom"), None);
        assert_eq!(gate.admit(&d(101, "mute"), "phantom"), None);
        assert_eq!(gate.admit(&d(102, "phantom mute"), "phantom"), Some("mute"));
        assert_eq!(gate.admit(&d(102, "phantom mute"), "phantom"), None);
    }
}
