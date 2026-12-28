//! Read-only, zero-copy reader for aurora's POSIX shared-memory meter block
//! (`/dev/shm/aurora-mon-<uid>`) and the signal processing on top of it.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

/// "AURORAM1"
pub const SHM_MAGIC: u64 = 0x4155_524F_5241_4D31;

/// Mirror of `aurora-dsp`'s `SharedMonState`. Field order and types must match
/// byte for byte; see the layout test below.
#[allow(dead_code)]
#[repr(C)]
pub struct SharedMonState {
    pub magic: AtomicU64,
    pub volume_db_millidb: AtomicI32,
    pub dim_db_millidb: AtomicI32,
    pub muted: AtomicBool,
    pub dimmed: AtomicBool,
    pub ducked: AtomicBool,
    pub eq_enabled: AtomicBool,
    pub eq_auto_active: AtomicBool,
    pub reset_clip: AtomicBool,
    pub _pad: [u8; 2],
    pub mode: AtomicU32,
    pub sample_rate: AtomicU32,
    pub peak_l_bits: AtomicU32,
    pub peak_r_bits: AtomicU32,
    pub hold_l_bits: AtomicU32,
    pub hold_r_bits: AtomicU32,
    pub rms_bits: AtomicU32,
    pub corr_bits: AtomicU32,
    pub clip_count: AtomicU64,
    pub callback_count: AtomicU64,
}

/// Raw linear-amplitude meter values.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RawMeters {
    pub peak: f32,
    pub rms: f32,
    pub corr: f32,
    pub callbacks: u64,
}

struct Mapping {
    ptr: *const SharedMonState,
    inode: u64,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from a successful mmap of exactly this length.
        unsafe {
            libc::munmap(
                self.ptr as *mut libc::c_void,
                std::mem::size_of::<SharedMonState>(),
            );
        }
    }
}

pub struct ShmReader {
    name: CString,
    mapping: Option<Mapping>,
    checked: Option<Instant>,
}

impl ShmReader {
    /// Opens aurora's segment, or the one named by `PRISM_DESK_SHM`.
    pub fn new() -> Self {
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let name = std::env::var("PRISM_DESK_SHM")
            .ok()
            .filter(|n| !n.is_empty() && !n.contains('\0'))
            .unwrap_or_else(|| format!("/aurora-mon-{uid}"));
        Self::with_name(&name)
    }

    pub fn with_name(name: &str) -> Self {
        Self {
            name: CString::new(name).expect("shm name has no NUL"),
            mapping: None,
            checked: None,
        }
    }

    /// Current meters, or `None` when the segment is missing or foreign.
    pub fn read(&mut self) -> Option<RawMeters> {
        // Re-stat once in a while: the segment may appear, vanish or be replaced.
        if self
            .checked
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.checked = Some(Instant::now());
            self.refresh();
        }
        let m = self.mapping.as_ref()?;
        // SAFETY: the mapping is live and at least as large as the struct. It is
        // read-only, so only Relaxed loads of word size or smaller are used.
        let s = unsafe { &*m.ptr };
        if s.magic.load(Ordering::Relaxed) != SHM_MAGIC {
            return None;
        }
        let f = |a: &AtomicU32| {
            let v = f32::from_bits(a.load(Ordering::Relaxed));
            if v.is_finite() {
                v
            } else {
                0.0
            }
        };
        Some(RawMeters {
            peak: f(&s.peak_l_bits).max(f(&s.peak_r_bits)),
            rms: f(&s.rms_bits),
            corr: f(&s.corr_bits),
            callbacks: s.callback_count.load(Ordering::Relaxed),
        })
    }

    fn refresh(&mut self) {
        // SAFETY: plain POSIX calls on a valid C string and our own descriptor.
        unsafe {
            let fd = libc::shm_open(self.name.as_ptr(), libc::O_RDONLY, 0);
            if fd < 0 {
                self.mapping = None;
                return;
            }
            let mut st: libc::stat = std::mem::zeroed();
            let len = std::mem::size_of::<SharedMonState>();
            if libc::fstat(fd, &mut st) != 0 || (st.st_size as usize) < len {
                self.mapping = None;
            } else if self.mapping.as_ref().is_none_or(|m| m.inode != st.st_ino) {
                let ptr = libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                self.mapping = (ptr != libc::MAP_FAILED).then(|| Mapping {
                    ptr: ptr as *const SharedMonState,
                    inode: st.st_ino,
                });
            }
            libc::close(fd);
        }
    }
}

/// Smoothed values handed to shaders and LEDs, all in `0..=1`.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct AudioFrame {
    pub rms: f32,
    pub peak: f32,
    pub stereo_width: f32,
    pub beat: f32,
}

/// Maps linear amplitude onto a perceptual 0..1 scale covering -48..0 dBFS.
pub fn level(amplitude: f32) -> f32 {
    if amplitude <= 0.0 {
        return 0.0;
    }
    ((20.0 * amplitude.log10() + 48.0) / 48.0).clamp(0.0, 1.0)
}

/// The DSP stops updating when PipeWire suspends the node, leaving the last
/// values behind, so a frozen callback counter counts as silence.
const STALE_AFTER: f32 = 0.5;
const BEAT_REFRACTORY: f32 = 0.18;
const BEAT_THRESHOLD: f32 = 0.09;

#[derive(Default)]
pub struct AudioProcessor {
    frame: AudioFrame,
    average: f32,
    since_callback: f32,
    since_beat: f32,
    last_callbacks: Option<u64>,
    clock: f32,
    live: bool,
}

impl AudioProcessor {
    pub fn is_live(&self) -> bool {
        self.live
    }

    pub fn process(&mut self, raw: Option<RawMeters>, dt: f32) -> AudioFrame {
        let dt = dt.clamp(0.0, 0.25);
        self.clock = (self.clock + dt) % 3600.0;
        self.since_beat += dt;
        self.since_callback += dt;
        if let Some(r) = raw {
            if self.last_callbacks.is_some_and(|c| c != r.callbacks) {
                self.since_callback = 0.0;
            } else if self.last_callbacks.is_none() {
                self.since_callback = STALE_AFTER;
            }
            self.last_callbacks = Some(r.callbacks);
        }
        let audible = raw.filter(|r| self.since_callback < STALE_AFTER && r.peak > 1e-3);
        self.live = audible.is_some();

        let (rms, peak, width) = match audible {
            Some(r) => (level(r.rms), level(r.peak), (1.0 - r.corr).clamp(0.0, 1.0)),
            None => {
                // Idle waveform: two slow incommensurate sines.
                let t = self.clock;
                let w = 0.5 + 0.3 * (t * 0.7).sin() + 0.2 * (t * 1.9).sin();
                (0.10 + 0.08 * w, 0.16 + 0.10 * w, 0.25)
            }
        };

        // Fast attack, slow release.
        let follow = |cur: f32, target: f32, up: f32, down: f32| {
            let rate = if target > cur { up } else { down };
            cur + (target - cur) * (1.0 - (-rate * dt).exp())
        };
        self.frame.rms = follow(self.frame.rms, rms, 18.0, 6.0);
        self.frame.peak = follow(self.frame.peak, peak, 40.0, 5.0);
        self.frame.stereo_width = follow(self.frame.stereo_width, width, 4.0, 4.0);

        self.frame.beat *= (-7.0 * dt).exp();
        if self.live && peak - self.average > BEAT_THRESHOLD && self.since_beat > BEAT_REFRACTORY {
            self.frame.beat = 1.0;
            self.since_beat = 0.0;
        }
        self.average = follow(self.average, peak, 5.0, 3.0);
        self.frame
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct AudioReport {
    pub shm_present: bool,
    pub live: bool,
    #[serde(flatten)]
    pub frame: AudioFrame,
}

/// Watches the meters for `window` and returns the settled result.
pub fn sample(window: Duration) -> AudioReport {
    let mut reader = ShmReader::new();
    let mut proc = AudioProcessor::default();
    let step = Duration::from_millis(10);
    let start = Instant::now();
    let mut report = AudioReport {
        shm_present: false,
        live: false,
        frame: AudioFrame::default(),
    };
    let mut last = start;
    while start.elapsed() < window {
        let raw = reader.read();
        let now = Instant::now();
        report.frame = proc.process(raw, (now - last).as_secs_f32());
        report.shm_present = raw.is_some();
        report.live |= proc.is_live();
        last = now;
        std::thread::sleep(step);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn layout_matches_aurora_dsp() {
        assert_eq!(size_of::<SharedMonState>(), 72);
        assert_eq!(align_of::<SharedMonState>(), 8);
        macro_rules! at {
            ($($field:ident = $off:expr),* $(,)?) => {
                $(assert_eq!(offset_of!(SharedMonState, $field), $off, stringify!($field));)*
            };
        }
        at!(
            magic = 0,
            volume_db_millidb = 8,
            dim_db_millidb = 12,
            muted = 16,
            dimmed = 17,
            ducked = 18,
            eq_enabled = 19,
            eq_auto_active = 20,
            reset_clip = 21,
            _pad = 22,
            mode = 24,
            sample_rate = 28,
            peak_l_bits = 32,
            peak_r_bits = 36,
            hold_l_bits = 40,
            hold_r_bits = 44,
            rms_bits = 48,
            corr_bits = 52,
            clip_count = 56,
            callback_count = 64,
        );
    }

    #[test]
    fn reads_a_real_segment_read_only() {
        let name = format!("/prism-desk-test-{}", std::process::id());
        let cname = CString::new(name.clone()).unwrap();
        let mut bytes = [0u8; 72];
        bytes[0..8].copy_from_slice(&SHM_MAGIC.to_le_bytes());
        bytes[32..36].copy_from_slice(&0.25f32.to_le_bytes());
        bytes[36..40].copy_from_slice(&0.5f32.to_le_bytes());
        bytes[48..52].copy_from_slice(&0.125f32.to_le_bytes());
        bytes[52..56].copy_from_slice(&(-0.5f32).to_le_bytes());
        bytes[64..72].copy_from_slice(&7u64.to_le_bytes());
        let path = format!("/dev/shm{name}");
        std::fs::write(&path, bytes).unwrap();
        let got = ShmReader::with_name(&name).read();
        // SAFETY: unlinking the segment this test created.
        unsafe { libc::shm_unlink(cname.as_ptr()) };
        assert_eq!(
            got,
            Some(RawMeters {
                peak: 0.5,
                rms: 0.125,
                corr: -0.5,
                callbacks: 7
            })
        );
    }

    #[test]
    fn missing_segment_is_not_an_error() {
        assert!(ShmReader::with_name("/prism-desk-does-not-exist")
            .read()
            .is_none());
    }

    fn meters(peak: f32, callbacks: u64) -> Option<RawMeters> {
        Some(RawMeters {
            peak,
            rms: peak * 0.5,
            corr: 1.0,
            callbacks,
        })
    }

    #[test]
    fn transient_triggers_beat_then_decays() {
        let mut p = AudioProcessor::default();
        for i in 0..100 {
            p.process(meters(0.02, i), 0.01);
        }
        assert!(p.process(meters(0.9, 101), 0.01).beat > 0.99);
        let mut last = 1.0;
        for i in 102..150 {
            last = p.process(meters(0.02, i), 0.01).beat;
        }
        assert!(last < 0.1);
    }

    #[test]
    fn frozen_counter_falls_back_to_idle() {
        let mut p = AudioProcessor::default();
        p.process(meters(0.9, 1), 0.01);
        p.process(meters(0.9, 2), 0.01);
        assert!(p.is_live());
        let mut f = AudioFrame::default();
        for _ in 0..300 {
            f = p.process(meters(0.9, 2), 0.01);
        }
        assert!(!p.is_live());
        assert!(f.peak > 0.0 && f.peak < 0.4);
    }
}
