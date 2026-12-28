//! Lock-free POSIX shared memory linking the control processes to the plugin.
//!
//! The segment holds two filter slots. A writer fills the inactive slot under a
//! per-slot sequence counter (odd while being written), publishes it by flipping
//! the active index and then bumps a generation counter. The real-time reader
//! only performs atomic loads: it never blocks, and discards a copy if the
//! sequence counter moved while it was reading. Writers serialise among
//! themselves with `flock`.
//!
//! Every field is an atomic, so concurrent access is never a data race.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::MAX_TAPS;

/// "SONARRM1"
pub const SHM_MAGIC: u64 = 0x534F_4E41_5252_4D31;
pub const SHM_VERSION: u32 = 1;
pub const NAME_LEN: usize = 64;
/// Environment variable that overrides the segment path (used by tests).
pub const SHM_ENV: &str = "SONAR_ROOM_SHM";

#[repr(C)]
struct Slot {
    seq: AtomicU64,
    taps: AtomicU32,
    sample_rate: AtomicU32,
    name: [AtomicU8; NAME_LEN],
    left: [AtomicU32; MAX_TAPS],
    right: [AtomicU32; MAX_TAPS],
}

#[repr(C)]
struct Layout {
    magic: AtomicU64,
    version: AtomicU32,
    active: AtomicU32,
    generation: AtomicU64,
    /// f32 bit patterns.
    wet: AtomicU32,
    dry: AtomicU32,
    bypass: AtomicU32,
    reserved: AtomicU32,
    slots: [Slot; 2],
}

const SIZE: usize = std::mem::size_of::<Layout>();

/// `$SONAR_ROOM_SHM`, or `/dev/shm/sonar-room-<uid>`.
pub fn default_path() -> PathBuf {
    match std::env::var_os(SHM_ENV) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        // SAFETY: getuid cannot fail.
        _ => PathBuf::from(format!("/dev/shm/sonar-room-{}", unsafe { libc::getuid() })),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mix {
    pub wet: f32,
    pub dry: f32,
    pub bypass: bool,
}

/// Description of the filter copied out by [`Shm::read_filter`].
#[derive(Clone, Copy, Debug)]
pub struct FilterInfo {
    pub generation: u64,
    pub taps: usize,
    pub sample_rate: u32,
    name: [u8; NAME_LEN],
}

impl FilterInfo {
    pub fn name(&self) -> String {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
        String::from_utf8_lossy(&self.name[..end]).into_owned()
    }
}

struct FileLock<'a>(&'a File);

impl<'a> FileLock<'a> {
    fn exclusive(file: &'a File) -> io::Result<Self> {
        // SAFETY: the descriptor is owned by `file`, which outlives the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(file))
    }
}

impl Drop for FileLock<'_> {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// A mapping of the shared segment.
pub struct Shm {
    ptr: *mut Layout,
    file: File,
    writable: bool,
}

// SAFETY: the mapping only contains atomics.
unsafe impl Send for Shm {}
// SAFETY: as above.
unsafe impl Sync for Shm {}

impl Shm {
    /// Open the segment for reading and writing, creating it if needed.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        check_owner(&file)?;
        let lock = FileLock::exclusive(&file)?;
        // Only ever grow: shrinking would fault processes that have it mapped.
        if file.metadata()?.len() < SIZE as u64 {
            file.set_len(SIZE as u64)?;
        }
        let ptr = map(&file, libc::PROT_READ | libc::PROT_WRITE)?;
        drop(lock);
        let shm = Self {
            ptr,
            file,
            writable: true,
        };
        shm.initialise()?;
        Ok(shm)
    }

    /// Map an existing segment read-only without creating or modifying it.
    pub fn open_read_only(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        check_owner(&file)?;
        if file.metadata()?.len() < SIZE as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "segment too small",
            ));
        }
        let ptr = map(&file, libc::PROT_READ)?;
        let shm = Self {
            ptr,
            file,
            writable: false,
        };
        if !shm.is_initialised() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a sonar-room segment",
            ));
        }
        Ok(shm)
    }

    fn layout(&self) -> &Layout {
        // SAFETY: `ptr` is a live, page-aligned mapping of at least SIZE bytes,
        // and every bit pattern is valid for the atomic fields.
        unsafe { &*self.ptr }
    }

    fn is_initialised(&self) -> bool {
        let l = self.layout();
        l.magic.load(Ordering::Acquire) == SHM_MAGIC
            && l.version.load(Ordering::Relaxed) == SHM_VERSION
    }

    fn initialise(&self) -> io::Result<()> {
        let _lock = FileLock::exclusive(&self.file)?;
        if self.is_initialised() {
            return Ok(());
        }
        let l = self.layout();
        l.magic.store(0, Ordering::Release);
        l.version.store(SHM_VERSION, Ordering::Relaxed);
        l.active.store(0, Ordering::Relaxed);
        l.generation.store(0, Ordering::Relaxed);
        l.wet.store(1.0f32.to_bits(), Ordering::Relaxed);
        l.dry.store(0.0f32.to_bits(), Ordering::Relaxed);
        l.bypass.store(0, Ordering::Relaxed);
        for slot in &l.slots {
            slot.seq.store(0, Ordering::Relaxed);
            slot.taps.store(0, Ordering::Relaxed);
        }
        l.magic.store(SHM_MAGIC, Ordering::Release);
        Ok(())
    }

    /// Publish a new stereo filter. Not real-time safe.
    pub fn publish(
        &self,
        name: &str,
        sample_rate: u32,
        left: &[f32],
        right: &[f32],
    ) -> io::Result<u64> {
        let invalid = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
        if !self.writable {
            return Err(invalid("segment is mapped read-only"));
        }
        if left.len() != right.len() || left.is_empty() || left.len() > MAX_TAPS {
            return Err(invalid(
                "filters must have equal length between 1 and 16384 taps",
            ));
        }
        if left.iter().chain(right).any(|v| !v.is_finite()) {
            return Err(invalid("filter contains non-finite values"));
        }
        let _lock = FileLock::exclusive(&self.file)?;
        let l = self.layout();
        let index = 1 - (l.active.load(Ordering::Relaxed) & 1);
        let slot = &l.slots[index as usize];
        // Force odd even if an earlier writer died mid-update.
        let writing = slot.seq.load(Ordering::Relaxed) | 1;
        slot.seq.store(writing, Ordering::Relaxed);
        fence(Ordering::Release);

        slot.taps.store(left.len() as u32, Ordering::Relaxed);
        slot.sample_rate.store(sample_rate, Ordering::Relaxed);
        let mut len = name.len().min(NAME_LEN - 1);
        while !name.is_char_boundary(len) {
            len -= 1;
        }
        for (i, b) in slot.name.iter().enumerate() {
            let byte = if i < len { name.as_bytes()[i] } else { 0 };
            b.store(byte, Ordering::Relaxed);
        }
        for (dst, src) in [(&slot.left, left), (&slot.right, right)] {
            for (d, s) in dst.iter().zip(src) {
                d.store(s.to_bits(), Ordering::Relaxed);
            }
        }

        slot.seq.store(writing + 1, Ordering::Release);
        l.active.store(index, Ordering::Release);
        Ok(l.generation.fetch_add(1, Ordering::Release) + 1)
    }

    /// Set wet/dry gains (clamped to 0..=1) and bypass.
    pub fn set_mix(&self, mix: Mix) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "segment is mapped read-only",
            ));
        }
        let l = self.layout();
        l.wet.store(unit(mix.wet, 1.0).to_bits(), Ordering::Relaxed);
        l.dry.store(unit(mix.dry, 0.0).to_bits(), Ordering::Relaxed);
        l.bypass.store(mix.bypass as u32, Ordering::Relaxed);
        Ok(())
    }

    /// Real-time safe.
    pub fn mix(&self) -> Mix {
        let l = self.layout();
        Mix {
            wet: unit(f32::from_bits(l.wet.load(Ordering::Relaxed)), 1.0),
            dry: unit(f32::from_bits(l.dry.load(Ordering::Relaxed)), 0.0),
            bypass: l.bypass.load(Ordering::Relaxed) != 0,
        }
    }

    /// Number of filters published so far. Real-time safe.
    pub fn generation(&self) -> u64 {
        self.layout().generation.load(Ordering::Acquire)
    }

    /// Copy the active filter into `left`/`right`. Real-time safe.
    ///
    /// Returns `None` if nothing has been published or a writer interfered; the
    /// caller should simply try again later.
    pub fn read_filter(&self, left: &mut [f32], right: &mut [f32]) -> Option<FilterInfo> {
        let l = self.layout();
        let generation = l.generation.load(Ordering::Acquire);
        if generation == 0 {
            return None;
        }
        let slot = &l.slots[(l.active.load(Ordering::Acquire) & 1) as usize];
        let seq = slot.seq.load(Ordering::Acquire);
        if seq & 1 != 0 {
            return None;
        }
        let taps = slot.taps.load(Ordering::Relaxed) as usize;
        if taps == 0 || taps > MAX_TAPS || taps > left.len() || taps > right.len() {
            return None;
        }
        let mut name = [0u8; NAME_LEN];
        for (d, s) in name.iter_mut().zip(&slot.name) {
            *d = s.load(Ordering::Relaxed);
        }
        let sample_rate = slot.sample_rate.load(Ordering::Relaxed);
        for (d, s) in left[..taps].iter_mut().zip(&slot.left) {
            *d = f32::from_bits(s.load(Ordering::Relaxed));
        }
        for (d, s) in right[..taps].iter_mut().zip(&slot.right) {
            *d = f32::from_bits(s.load(Ordering::Relaxed));
        }
        fence(Ordering::Acquire);
        if slot.seq.load(Ordering::Relaxed) != seq {
            return None;
        }
        Some(FilterInfo {
            generation,
            taps,
            sample_rate,
            name,
        })
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from mmap with length SIZE and is unmapped once.
        unsafe { libc::munmap(self.ptr.cast(), SIZE) };
    }
}

fn unit(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

/// `/dev/shm` is world-writable: refuse a segment planted by someone else.
fn check_owner(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    // SAFETY: getuid cannot fail.
    if meta.uid() != unsafe { libc::getuid() } || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "shared memory segment is not a regular file owned by this user",
        ));
    }
    Ok(())
}

fn map(file: &File, protection: libc::c_int) -> io::Result<*mut Layout> {
    // SAFETY: mapping a file descriptor we own; the result is checked.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SIZE,
            protection,
            libc::MAP_SHARED | libc::MAP_POPULATE,
            file.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(ptr.cast())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new(tag: &str) -> Self {
            let p =
                std::env::temp_dir().join(format!("sonar-room-shm-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_file(&p);
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn publish_and_read_back_across_mappings() {
        let t = Temp::new("roundtrip");
        let writer = Shm::open(&t.0).unwrap();
        let reader = Shm::open(&t.0).unwrap();
        let (mut l, mut r) = (vec![0.0; MAX_TAPS], vec![0.0; MAX_TAPS]);
        assert!(reader.read_filter(&mut l, &mut r).is_none());
        for i in 1..=5u64 {
            let h = vec![i as f32; 100 * i as usize];
            assert_eq!(writer.publish("abc", 48_000, &h, &h).unwrap(), i);
            let info = reader.read_filter(&mut l, &mut r).unwrap();
            assert_eq!((info.generation, info.taps), (i, h.len()));
            assert_eq!(info.name(), "abc");
            assert_eq!(&l[..info.taps], &h[..]);
        }
    }

    #[test]
    fn mix_is_clamped_and_reopen_keeps_state() {
        let t = Temp::new("mix");
        let a = Shm::open(&t.0).unwrap();
        a.set_mix(Mix {
            wet: 3.0,
            dry: f32::NAN,
            bypass: true,
        })
        .unwrap();
        a.publish("x", 48_000, &[1.0], &[1.0]).unwrap();
        drop(a);
        let b = Shm::open_read_only(&t.0).unwrap();
        assert_eq!(
            b.mix(),
            Mix {
                wet: 1.0,
                dry: 0.0,
                bypass: true
            }
        );
        assert_eq!(b.generation(), 1);
        assert!(b.publish("y", 48_000, &[1.0], &[1.0]).is_err());
    }

    #[test]
    fn rejects_bad_filters_and_long_names_are_truncated() {
        let t = Temp::new("bad");
        let s = Shm::open(&t.0).unwrap();
        assert!(s.publish("n", 48_000, &[], &[]).is_err());
        assert!(s.publish("n", 48_000, &[1.0], &[1.0, 2.0]).is_err());
        assert!(s.publish("n", 48_000, &[f32::NAN], &[0.0]).is_err());
        let long = vec![0.0; MAX_TAPS + 1];
        assert!(s.publish("n", 48_000, &long, &long).is_err());
        s.publish(&"é".repeat(60), 48_000, &[1.0], &[1.0]).unwrap();
        let (mut l, mut r) = ([0.0; 1], [0.0; 1]);
        assert_eq!(
            s.read_filter(&mut l, &mut r).unwrap().name(),
            "é".repeat(31)
        );
    }

    #[test]
    fn concurrent_reader_never_sees_a_torn_filter() {
        let t = Temp::new("torn");
        let writer = Shm::open(&t.0).unwrap();
        let reader = Shm::open(&t.0).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 1..400 {
                    let h = vec![i as f32; MAX_TAPS];
                    writer.publish("t", 48_000, &h, &h).unwrap();
                }
                done.store(true, Ordering::Release);
            });
            let (mut l, mut r) = (vec![0.0; MAX_TAPS], vec![0.0; MAX_TAPS]);
            while !done.load(Ordering::Acquire) {
                if reader.read_filter(&mut l, &mut r).is_some() {
                    let v = l[0];
                    assert!(l.iter().chain(&r).all(|&x| x == v));
                }
            }
        });
    }
}
