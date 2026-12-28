//! Device auto-switching driven by `pactl subscribe` events. The daemon sleeps
//! in blocking reads; it never polls.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::pipewire::Graph;
use crate::profile::{config_dir, Store};

/// Quiet period that ends a burst of events.
const SETTLE: Duration = Duration::from_millis(250);
/// Longest a continuous stream of events can postpone evaluation.
const MAX_SETTLE: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Case-insensitive substring of the sink's name, description or port.
    #[serde(rename = "match")]
    pub pattern: String,
    pub profile: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Profile for devices no rule matches.
    pub fallback: Option<String>,
    #[serde(rename = "rule")]
    pub rules: Vec<Rule>,
}

const DEFAULT_RULES: &[(&str, &str)] = &[
    ("airpods", "airpods-pro-3"),
    ("hi-x25", "austrian-audio-hix25bt"),
    ("hix25", "austrian-audio-hix25bt"),
    ("hd 458", "sennheiser-hd458bt"),
    ("hd458", "sennheiser-hd458bt"),
    ("hd 280", "sennheiser-hd280pro"),
    ("hd280", "sennheiser-hd280pro"),
    ("mackie", "mackie-cr3"),
    ("cr3", "mackie-cr3"),
    ("minifuse", "mackie-cr3"),
];

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("config.toml");
        match fs::read_to_string(&path) {
            Ok(t) => toml::from_str(&t).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// User rules take precedence over the built-in ones.
    pub fn profile_for(&self, identity: &str) -> &str {
        let user = self
            .rules
            .iter()
            .filter(|r| !r.pattern.is_empty())
            .map(|r| (r.pattern.as_str(), r.profile.as_str()));
        user.chain(DEFAULT_RULES.iter().copied())
            .find(|(pattern, _)| identity.contains(&pattern.to_lowercase()))
            .map(|(_, profile)| profile)
            .or(self.fallback.as_deref())
            .unwrap_or("flat")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Detection {
    pub device: String,
    pub description: String,
    pub profile: String,
}

pub fn detect(config: &Config) -> Result<Detection> {
    let graph = Graph::query()?;
    let sink = graph.corrected_device().context("no default sink")?;
    let identity = sink.identity();
    Ok(Detection {
        device: format!(
            "{}:{}",
            sink.name,
            sink.active_port.as_deref().unwrap_or("")
        ),
        description: sink.description.clone(),
        profile: config.profile_for(&identity).to_string(),
    })
}

pub fn lock_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(d) => PathBuf::from(d).join("sonar-room.lock"),
        // SAFETY: getuid cannot fail.
        None => PathBuf::from(format!("/tmp/sonar-room-{}.lock", unsafe {
            libc::getuid()
        })),
    }
}

fn try_lock(file: &File) -> bool {
    // SAFETY: the descriptor is valid for the duration of the call.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Whether another process currently holds the daemon lock.
pub fn daemon_running() -> bool {
    File::open(lock_path()).is_ok_and(|f| !try_lock(&f))
}

fn subscribe() -> Result<(Child, Receiver<String>)> {
    let mut command = Command::new("pactl");
    command
        .arg("subscribe")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    // SAFETY: prctl is async-signal-safe. It ends pactl if the daemon dies.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = command.spawn().context("starting pactl subscribe")?;
    let stdout = child.stdout.take().context("pactl has no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout)
            .lines()
            .map_while(std::io::Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    Ok((child, rx))
}

/// Events that can change which device is being corrected.
fn relevant(line: &str) -> bool {
    [" on sink #", " on sink-input #", " on server", " on card #"]
        .iter()
        .any(|k| line.contains(k))
}

/// Block until something relevant happens and the burst settles. Returns false
/// when the event stream closes.
fn next_change(events: &Receiver<String>) -> bool {
    loop {
        match events.recv() {
            Ok(line) if relevant(&line) => break,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    let start = Instant::now();
    while start.elapsed() < MAX_SETTLE && events.recv_timeout(SETTLE).is_ok() {}
    true
}

/// Loads the matching profile whenever the corrected device changes, leaving
/// manual `profile set` choices alone otherwise.
struct Switcher {
    store: Store,
    last: Option<Detection>,
}

impl Switcher {
    fn update(&mut self) {
        let result = Config::load().and_then(|config| detect(&config));
        let found = match result {
            Ok(d) => d,
            Err(e) => return eprintln!("sonar-room: device detection failed: {e:#}"),
        };
        if self.last.as_ref() == Some(&found) {
            return;
        }
        match self.store.activate(&found.profile) {
            Ok(_) => {
                println!("{} -> profile {}", found.description, found.profile);
                self.last = Some(found);
            }
            Err(e) => eprintln!("sonar-room: cannot load {}: {e:#}", found.profile),
        }
    }
}

/// Evaluate the current device once and load its profile.
pub fn apply_once() -> Result<()> {
    let found = detect(&Config::load()?)?;
    Store::open()?.activate(&found.profile)?;
    println!("{} -> profile {}", found.description, found.profile);
    Ok(())
}

pub fn run() -> Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path())?;
    if !try_lock(&lock) {
        bail!("another sonar-room daemon is already running");
    }
    let store = Store::open()?;
    // /dev/shm is empty after a reboot: restore the last choice before anything.
    if let Err(e) = store.state().and_then(|s| store.activate(&s.profile)) {
        eprintln!("sonar-room: could not restore the last profile: {e:#}");
    }
    let mut switcher = Switcher { store, last: None };
    let mut backoff = Duration::from_secs(1);
    loop {
        // Subscribe first so no change can slip between query and subscription.
        let (mut child, events) = subscribe()?;
        let started = Instant::now();
        switcher.update();
        while next_change(&events) {
            switcher.update();
        }
        let _ = child.kill();
        let _ = child.wait();
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        eprintln!("sonar-room: lost the audio server, reconnecting in {backoff:?}");
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_rules_cover_the_builtin_profiles() {
        let c = Config::default();
        for (identity, want) in [
            ("kieran's airpods pro | bluez_output.x", "airpods-pro-3"),
            ("austrian audio hi-x25bt", "austrian-audio-hix25bt"),
            ("hd 458bt", "sennheiser-hd458bt"),
            ("arturia minifuse 1 main output l/r", "mackie-cr3"),
            ("built-in audio digital stereo (hdmi)", "flat"),
        ] {
            assert_eq!(c.profile_for(identity), want, "{identity}");
        }
        for (_, profile) in DEFAULT_RULES {
            assert!(crate::autoeq::builtin(profile).is_some());
        }
    }

    #[test]
    fn user_rules_and_fallback_override() {
        let c: Config = toml::from_str(
            "fallback = \"x\"\n[[rule]]\nmatch = \"MiniFuse\"\nprofile = \"desk\"\n",
        )
        .unwrap();
        assert_eq!(c.profile_for("arturia minifuse 1"), "desk");
        assert_eq!(c.profile_for("hdmi"), "x");
        assert!(toml::from_str::<Config>("typo = 1").is_err());
    }

    #[test]
    fn filters_events_and_settles() {
        assert!(relevant("Event 'change' on sink #101"));
        assert!(relevant("Event 'change' on server #4294967295"));
        assert!(!relevant("Event 'new' on client #7"));
        assert!(!relevant("Event 'change' on source #3"));
        let (tx, rx) = mpsc::channel();
        tx.send("Event 'new' on client #1".to_string()).unwrap();
        tx.send("Event 'change' on sink #1".to_string()).unwrap();
        assert!(next_change(&rx));
        drop(tx);
        assert!(!next_change(&rx));
    }
}
