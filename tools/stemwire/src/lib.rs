//! stemwire DSP core: streaming 4-stem separator, shared-memory control plane and
//! the LADSPA plugin that PipeWire loads (`libstemwire_ladspa.so`).

pub mod engine;
pub mod ladspa;
pub mod separator;
pub mod shm;

/// Number of stems.
pub const STEMS: usize = 4;

/// Stem index order used everywhere (shared memory, meters, separator output).
pub const STEM_NAMES: [&str; STEMS] = ["vocals", "drums", "bass", "other"];
pub const VOCALS: usize = 0;
pub const DRUMS: usize = 1;
pub const BASS: usize = 2;
pub const OTHER: usize = 3;
