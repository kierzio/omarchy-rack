//! Mixer operations shared by the CLI and the TUI.

use std::time::Duration;

use clap::ValueEnum;
use stemwire_ladspa::shm::Shm;
use stemwire_ladspa::{BASS, DRUMS, OTHER, STEMS, VOCALS};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Stem {
    Vocals,
    Drums,
    Bass,
    Other,
}

impl Stem {
    pub fn index(self) -> usize {
        match self {
            Stem::Vocals => VOCALS,
            Stem::Drums => DRUMS,
            Stem::Bass => BASS,
            Stem::Other => OTHER,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Preset {
    /// Everything at 0 dB
    Flat,
    /// Vocals muted
    Karaoke,
    DrumsOnly,
    BassIsolate,
    /// Vocals only
    Acapella,
}

pub const PRESETS: [Preset; 5] = [
    Preset::Flat,
    Preset::Karaoke,
    Preset::DrumsOnly,
    Preset::BassIsolate,
    Preset::Acapella,
];

impl Preset {
    pub fn name(self) -> &'static str {
        match self {
            Preset::Flat => "flat",
            Preset::Karaoke => "karaoke",
            Preset::DrumsOnly => "drums-only",
            Preset::BassIsolate => "bass-isolate",
            Preset::Acapella => "acapella",
        }
    }

    fn muted(self, stem: usize) -> bool {
        match self {
            Preset::Flat => false,
            Preset::Karaoke => stem == VOCALS,
            Preset::DrumsOnly => stem != DRUMS,
            Preset::BassIsolate => stem != BASS,
            Preset::Acapella => stem != VOCALS,
        }
    }

    /// Replaces the whole mix: gains, mutes, solos and bypass.
    pub fn apply(self, shm: &Shm) {
        for s in 0..STEMS {
            shm.set_gain_db(s, 0.0);
            shm.set_soloed(s, false);
            shm.set_muted(s, self.muted(s));
        }
        shm.set_bypass(false);
    }
}

/// Whether a plugin instance is currently processing audio.
pub fn engine_active(shm: &Shm) -> bool {
    let before = shm.callbacks();
    // Longer than the largest common quantum (8192 frames at 48 kHz is 171 ms).
    std::thread::sleep(Duration::from_millis(200));
    shm.callbacks() != before
}

pub fn to_db(linear: f32) -> f32 {
    if linear > 1e-6 {
        20.0 * linear.log10()
    } else {
        f32::NEG_INFINITY
    }
}
