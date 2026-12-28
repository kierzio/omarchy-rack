//! Real-time DSP core of sonar-room.
//!
//! Built twice: as an `rlib` used by the `sonar-room` binary and as the
//! `cdylib` `libsonar_room_ladspa.so` loaded by PipeWire's filter-chain.

pub mod convolver;
pub mod ladspa;
pub mod shm;

/// Longest FIR filter supported per channel.
pub const MAX_TAPS: usize = 16_384;
