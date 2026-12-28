//! Superwhisper capture, with notification and lighting cues.
//!
//! `superwhisper read` returns the *latest* dictation whatever its age, so a
//! transcript is only accepted when it is newer than the one that existed before
//! recording started. A failed capture can never replay an old command.

use std::io::{BufRead, IsTerminal};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::system::{Config, have, run};

const CLI_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub struct Dictation {
    /// Changes with every new dictation: `(createdAt, session_id)`.
    pub id: (i64, i64),
    pub text: String,
}

pub fn dictation_from(value: &Value) -> Option<Dictation> {
    Some(Dictation {
        id: (
            value["createdAt"].as_i64()?,
            value["session_id"].as_i64().unwrap_or(0),
        ),
        text: value["text"].as_str()?.trim().to_string(),
    })
}

/// Strip a leading wake word ("phantom, mute"); `None` when it is absent.
pub fn after_wake_word<'a>(text: &'a str, wake: &str) -> Option<&'a str> {
    let text = text.trim_start();
    let mut rest = text;
    if let Some((first, tail)) = text.split_once([' ', ','])
        && first.eq_ignore_ascii_case("hey")
    {
        rest = tail.trim_start_matches([' ', ',']);
    }
    let head = rest.get(..wake.len())?;
    if wake.is_empty() || !head.eq_ignore_ascii_case(wake) {
        return None;
    }
    let tail = &rest[wake.len()..];
    if tail.chars().next().is_some_and(char::is_alphanumeric) {
        return None;
    }
    let command = tail
        .trim_start_matches([' ', ',', '.', ':', '!'])
        .trim_end();
    (!command.is_empty()).then_some(command)
}

pub struct Voice<'a> {
    pub config: &'a Config,
    /// How long to wait for a transcript after recording stops.
    pub transcript_wait: Duration,
}

impl Voice<'_> {
    fn json(&self, args: &[&str]) -> Result<Value> {
        let out = run(&self.config.superwhisper, args, CLI_TIMEOUT)?;
        serde_json::from_str(&out)
            .with_context(|| format!("unexpected `superwhisper {}` output", args.join(" ")))
    }

    pub fn status(&self) -> Result<Value> {
        self.json(&["status"])
    }

    /// The most recent dictation, if there is one.
    pub fn read(&self) -> Result<Option<Dictation>> {
        Ok(dictation_from(&self.json(&["read"])?))
    }

    /// Desktop notification plus case-light state. Cues are best effort.
    pub fn cue(&self, pattern: &str, message: &str) {
        if have(&self.config.aurora_glow) {
            let _ = run(&self.config.aurora_glow, &["show", pattern], CLI_TIMEOUT);
        }
        if !message.is_empty() && have(&self.config.notify_send) {
            let _ = run(
                &self.config.notify_send,
                &[
                    "--app-name=phantom",
                    "--expire-time=2500",
                    "--",
                    "phantom",
                    message,
                ],
                CLI_TIMEOUT,
            );
        }
    }

    /// Record one utterance and return its transcript.
    ///
    /// Recording ends on Enter (in a terminal), when Superwhisper is stopped by
    /// its own shortcut, or after `max`.
    pub fn listen(&self, max: Duration) -> Result<String> {
        if self.status()?["phase"] == "recording" {
            bail!("Superwhisper is already recording");
        }
        let before = self.read()?.map(|d| d.id);
        run(&self.config.superwhisper, &["start"], CLI_TIMEOUT)?;
        self.cue("dictating", "Listening…");

        let (tx, enter) = mpsc::channel();
        if std::io::stdin().is_terminal() {
            eprintln!("Listening. Press Enter to finish (max {}s).", max.as_secs());
            thread::spawn(move || {
                let mut line = String::new();
                let _ = std::io::stdin().lock().read_line(&mut line);
                let _ = tx.send(());
            });
        }

        let started = Instant::now();
        loop {
            if enter.try_recv().is_ok() || started.elapsed() >= max {
                break;
            }
            thread::sleep(Duration::from_millis(100));
            // Give the service a moment to enter the recording phase.
            if started.elapsed() > Duration::from_millis(800)
                && self.status().is_ok_and(|s| s["phase"] != "recording")
            {
                break;
            }
        }
        if self.status().is_ok_and(|s| s["phase"] == "recording")
            && let Err(e) = run(&self.config.superwhisper, &["stop"], CLI_TIMEOUT)
        {
            // Do not leave the microphone open.
            let _ = run(&self.config.superwhisper, &["cancel"], CLI_TIMEOUT);
            return Err(e);
        }
        self.cue("transcribing", "");

        let deadline = Instant::now() + self.transcript_wait;
        while Instant::now() < deadline {
            if let Some(d) = self.read()?
                && Some(d.id) != before
            {
                if d.text.is_empty() {
                    break;
                }
                return Ok(d.text);
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("no new dictation arrived (silence, or cancelled)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::testing::{isolated, temp_dir};
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn wake_word_is_required_and_stripped() {
        assert_eq!(after_wake_word("Phantom, mute.", "phantom"), Some("mute."));
        assert_eq!(after_wake_word("Hey phantom mute", "phantom"), Some("mute"));
        assert_eq!(after_wake_word("please mute", "phantom"), None);
        assert_eq!(after_wake_word("phantoms mute", "phantom"), None);
        assert_eq!(after_wake_word("phantom", "phantom"), None);
        assert_eq!(after_wake_word("é", "phantom"), None);
    }

    #[test]
    fn dictation_needs_timestamp_and_text() {
        let d = dictation_from(&json!({"createdAt": 5, "session_id": 2, "text": " hi "}));
        assert_eq!(d.map(|d| (d.id, d.text)), Some(((5, 2), "hi".into())));
        assert_eq!(dictation_from(&json!({"text": "hi"})), None);
    }

    /// A capture that produces nothing new must not return the old transcript.
    #[test]
    fn stale_transcript_is_never_replayed() {
        let dir = temp_dir("voice");
        let fake = dir.join("superwhisper");
        // Every capture "succeeds", but `read` keeps returning the old dictation.
        fs::write(
            &fake,
            "#!/bin/sh\ncase \"$1\" in\n status) echo '{\"phase\":\"idle\"}';;\n read) echo '{\"createdAt\":1,\"session_id\":1,\"text\":\"kill ollama\"}';;\nesac\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let mut config = isolated(&dir);
        config.superwhisper = fake.display().to_string();
        let voice = Voice {
            config: &config,
            transcript_wait: Duration::from_millis(300),
        };
        let err = voice.listen(Duration::from_millis(200)).unwrap_err();
        assert!(err.to_string().contains("no new dictation"), "{err}");
    }
}
