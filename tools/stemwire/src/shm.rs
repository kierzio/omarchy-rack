//! Lock-free control/meter block in POSIX shared memory (`/dev/shm/stemwire-<uid>`).
//!
//! The file is plain atomics, so the CLI, TUI and the real-time plugin can read
//! and write it concurrently without locks. An all-zero block means "flat":
//! 0 dB, nothing muted or soloed, no bypass.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering::*};

use crate::STEMS;

pub const SHM_MAGIC: u64 = 0x5354_454D_5749_5231; // "STEMWIR1"
pub const MIN_GAIN_MDB: i32 = -60_000;
pub const MAX_GAIN_MDB: i32 = 12_000;

/// Shared layout. Append new fields only at the end and bump the magic otherwise.
#[repr(C)]
pub struct ShmState {
    magic: AtomicU64,
    gain_mdb: [AtomicI32; STEMS],
    mute: [AtomicU32; STEMS],
    solo: [AtomicU32; STEMS],
    bypass: AtomicU32,
    sample_rate: AtomicU32,
    /// f32 bit patterns, in stem order (`vocals_rms`, `drums_rms`, `bass_rms`, `other_rms`).
    rms: [AtomicU32; STEMS],
    peak: [AtomicU32; STEMS],
    callbacks: AtomicU64,
}

impl ShmState {
    pub fn gain_db(&self, stem: usize) -> f32 {
        self.gain_mdb[stem]
            .load(Relaxed)
            .clamp(MIN_GAIN_MDB, MAX_GAIN_MDB) as f32
            / 1000.0
    }

    pub fn set_gain_db(&self, stem: usize, db: f32) {
        let mdb = if db.is_nan() { 0.0 } else { db * 1000.0 };
        let mdb = mdb.clamp(MIN_GAIN_MDB as f32, MAX_GAIN_MDB as f32).round() as i32;
        self.gain_mdb[stem].store(mdb, Relaxed);
    }

    pub fn muted(&self, stem: usize) -> bool {
        self.mute[stem].load(Relaxed) != 0
    }

    pub fn set_muted(&self, stem: usize, on: bool) {
        self.mute[stem].store(on as u32, Relaxed);
    }

    pub fn soloed(&self, stem: usize) -> bool {
        self.solo[stem].load(Relaxed) != 0
    }

    pub fn set_soloed(&self, stem: usize, on: bool) {
        self.solo[stem].store(on as u32, Relaxed);
    }

    pub fn bypass(&self) -> bool {
        self.bypass.load(Relaxed) != 0
    }

    pub fn set_bypass(&self, on: bool) {
        self.bypass.store(on as u32, Relaxed);
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Relaxed)
    }

    pub fn set_sample_rate(&self, sr: u32) {
        self.sample_rate.store(sr, Relaxed);
    }

    pub fn rms(&self, stem: usize) -> f32 {
        f32::from_bits(self.rms[stem].load(Relaxed))
    }

    pub fn peak(&self, stem: usize) -> f32 {
        f32::from_bits(self.peak[stem].load(Relaxed))
    }

    pub fn set_meter(&self, stem: usize, rms: f32, peak: f32) {
        self.rms[stem].store(rms.to_bits(), Relaxed);
        self.peak[stem].store(peak.to_bits(), Relaxed);
    }

    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(Relaxed)
    }

    pub fn count_callback(&self) {
        self.callbacks.fetch_add(1, Relaxed);
    }

    /// Effective linear gain of each stem after bypass, solo and mute.
    pub fn linear_gains(&self) -> [f32; STEMS] {
        if self.bypass() {
            return [1.0; STEMS];
        }
        let any_solo = (0..STEMS).any(|s| self.soloed(s));
        std::array::from_fn(|s| {
            let db = self.gain_db(s);
            let silent = self.muted(s)
                || (any_solo && !self.soloed(s))
                || db <= MIN_GAIN_MDB as f32 / 1000.0;
            if silent {
                0.0
            } else {
                10f32.powf(db / 20.0)
            }
        })
    }
}

/// An mmap of [`ShmState`].
pub struct Shm {
    ptr: *mut ShmState,
    path: PathBuf,
}

// SAFETY: the mapping is only accessed through atomics.
unsafe impl Send for Shm {}
unsafe impl Sync for Shm {}

/// `$STEMWIRE_SHM` if set (used by tests), else `/dev/shm/stemwire-<uid>`.
pub fn default_path() -> PathBuf {
    match std::env::var_os("STEMWIRE_SHM").filter(|p| !OsStr::is_empty(p)) {
        Some(p) => p.into(),
        // SAFETY: getuid cannot fail.
        None => format!("/dev/shm/stemwire-{}", unsafe { libc::getuid() }).into(),
    }
}

impl Shm {
    pub fn open_default() -> io::Result<Self> {
        Self::open(&default_path())
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let meta = file.metadata()?;
        // /dev/shm is world-writable: never trust a file someone else planted.
        // SAFETY: getuid cannot fail.
        if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "shared memory file is not a regular file owned by this user",
            ));
        }
        let size = std::mem::size_of::<ShmState>();
        if meta.len() < size as u64 {
            file.set_len(size as u64)?;
        }
        // SAFETY: mapping a file we own, at least `size` bytes long.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Best effort: keep the page resident for the audio thread.
        // SAFETY: ptr/size describe the mapping created above.
        unsafe { libc::mlock(ptr, size) };
        let shm = Shm {
            ptr: ptr.cast(),
            path: path.to_owned(),
        };
        match shm.magic.compare_exchange(0, SHM_MAGIC, SeqCst, SeqCst) {
            Ok(_) | Err(SHM_MAGIC) => Ok(shm),
            Err(other) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad shared memory magic {other:#x} in {}", path.display()),
            )),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::ops::Deref for Shm {
    type Target = ShmState;
    fn deref(&self) -> &ShmState {
        // SAFETY: page-aligned, large enough, and valid until drop.
        unsafe { &*self.ptr }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `open` mapped.
        unsafe { libc::munmap(self.ptr.cast(), std::mem::size_of::<ShmState>()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("stemwire-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn round_trip_between_two_mappings() {
        let path = temp("roundtrip");
        let a = Shm::open(&path).unwrap();
        assert_eq!(a.linear_gains(), [1.0; STEMS]);
        a.set_gain_db(2, -6.5);
        a.set_muted(0, true);
        a.set_soloed(3, true);
        a.set_sample_rate(48_000);
        a.set_meter(1, 0.25, 0.5);
        a.count_callback();

        let b = Shm::open(&path).unwrap();
        assert_eq!(b.gain_db(2), -6.5);
        assert!(b.muted(0) && b.soloed(3) && !b.muted(1));
        assert_eq!(b.sample_rate(), 48_000);
        assert_eq!((b.rms(1), b.peak(1)), (0.25, 0.5));
        assert_eq!(b.callbacks(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn solo_mute_bypass_and_clamping() {
        let path = temp("gains");
        let s = Shm::open(&path).unwrap();
        s.set_gain_db(0, 99.0);
        assert_eq!(s.gain_db(0), 12.0);
        s.set_gain_db(0, f32::NEG_INFINITY);
        assert_eq!(s.linear_gains()[0], 0.0);
        s.set_soloed(1, true);
        assert_eq!(s.linear_gains(), [0.0, 1.0, 0.0, 0.0]);
        s.set_muted(1, true);
        assert_eq!(s.linear_gains(), [0.0; STEMS]);
        s.set_bypass(true);
        assert_eq!(s.linear_gains(), [1.0; STEMS]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_foreign_contents_and_symlinks() {
        let path = temp("bad");
        std::fs::write(&path, [0xffu8; 128]).unwrap();
        assert!(Shm::open(&path).is_err());
        let link = temp("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Shm::open(&link).is_err());
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
