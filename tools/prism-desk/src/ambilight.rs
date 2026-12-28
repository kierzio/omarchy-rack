//! Alienware AW-ELC (187c:0550) LED output.
//!
//! Wire format: a 33-byte HID feature report (`0x03`, command, arguments,
//! zero padded) sent with `HIDIOCSFEATURE` behind the report-ID byte `0x00`,
//! so the ioctl buffer is 34 bytes.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::shaders::Palette;

pub const REPORT: usize = 33;
pub const BUFFER: usize = REPORT + 1;
pub const MAX_PER_PACKET: usize = 25;
pub const DEFAULT_ZONES: usize = 71;
/// The last zones drive the logo and power ring.
const ACCENT_ZONES: usize = 6;
const CHASSIS_SEGMENTS: usize = 6;

const CMD_REPORT: u8 = 0x20;
const CMD_COLOR: u8 = 0x27;

const fn hid_ioctl(nr: usize, len: usize) -> libc::c_ulong {
    ((3usize << 30) | (len << 16) | (('H' as usize) << 8) | nr) as libc::c_ulong
}
pub const HIDIOCSFEATURE: libc::c_ulong = hid_ioctl(0x06, BUFFER);
pub const HIDIOCGFEATURE: libc::c_ulong = hid_ioctl(0x07, BUFFER);

pub fn feature_report(payload: &[u8]) -> Result<[u8; BUFFER]> {
    if payload.len() > REPORT - 1 {
        bail!(
            "payload of {} bytes exceeds the {REPORT}-byte report",
            payload.len()
        );
    }
    let mut buf = [0u8; BUFFER];
    buf[1] = 0x03;
    buf[2..2 + payload.len()].copy_from_slice(payload);
    Ok(buf)
}

/// Sets the listed zones to one colour, effective immediately.
pub fn color_report(rgb: [u8; 3], zones: &[u8]) -> Result<[u8; BUFFER]> {
    if zones.is_empty() || zones.len() > MAX_PER_PACKET {
        bail!(
            "a colour report takes 1..={MAX_PER_PACKET} zones, got {}",
            zones.len()
        );
    }
    let mut p = vec![CMD_COLOR, rgb[0], rgb[1], rgb[2], 0, zones.len() as u8];
    p.extend_from_slice(zones);
    feature_report(&p)
}

pub fn to_rgb8(c: [f32; 3]) -> [u8; 3] {
    c.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Signals {
    pub time: f32,
    pub level: f32,
    pub beat: f32,
    pub stereo_width: f32,
    pub gpu_temp_norm: f32,
}

/// A contiguous run of zones sharing a colour.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub zones: Vec<u8>,
    pub color: [f32; 3],
}

/// Gradient across the chassis, beat flash, and a red-orange shift with heat.
pub fn compute_segments(zone_count: usize, palette: &Palette, s: Signals) -> Vec<Segment> {
    let zone_count = zone_count.clamp(1, 255);
    let accent = if zone_count > ACCENT_ZONES {
        ACCENT_ZONES
    } else {
        0
    };
    let chassis: Vec<u8> = (0..(zone_count - accent) as u8).collect();
    let per = chassis
        .len()
        .div_ceil(CHASSIS_SEGMENTS)
        .clamp(1, MAX_PER_PACKET);

    let heat = ((s.gpu_temp_norm - 0.6) / 0.4).clamp(0.0, 1.0);
    let hot = [1.0, 0.25, 0.02];
    let bright = 0.35 + 0.65 * s.level.clamp(0.0, 1.0);
    let finish = |c: [f32; 3]| mix(c, hot, heat * 0.8).map(|v| v * bright);

    let count = chassis.len().div_ceil(per);
    let mut out: Vec<Segment> = chassis
        .chunks(per)
        .enumerate()
        .map(|(i, zones)| {
            let x = i as f32 / (count.max(2) - 1) as f32;
            // Ping-pong drift; wider stereo spreads more of the gradient.
            let drift = 0.25 * (s.time * 0.35).sin() * (0.5 + s.stereo_width);
            let g = (x + drift).clamp(0.0, 1.0);
            let base = if g < 0.5 {
                mix(palette.low, palette.mid, g * 2.0)
            } else {
                mix(palette.mid, palette.high, g * 2.0 - 1.0)
            };
            Segment {
                zones: zones.to_vec(),
                color: finish(mix(base, palette.beat, s.beat * 0.75)),
            }
        })
        .collect();
    if accent > 0 {
        out.push(Segment {
            zones: (chassis.len() as u8..zone_count as u8).collect(),
            color: finish(mix(palette.high, palette.beat, s.beat)),
        });
    }
    out
}

/// Path of the AW-ELC hidraw node, found through sysfs without opening it.
pub fn find_device() -> Option<PathBuf> {
    std::fs::read_dir("/sys/class/hidraw")
        .ok()?
        .flatten()
        .find_map(|e| {
            let uevent = std::fs::read_to_string(e.path().join("device/uevent")).ok()?;
            uevent
                .contains("0000187C:00000550")
                .then(|| PathBuf::from("/dev").join(e.file_name()))
        })
}

struct Elc {
    file: File,
    settle: Duration,
}

impl Elc {
    fn open(settle: Duration) -> Result<Self> {
        let path = find_device().ok_or_else(|| anyhow!("AW-ELC (187c:0550) not found"))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Self { file, settle })
    }

    /// Sends a report, waits, and reads the reply as the firmware expects.
    fn transfer(&self, mut buf: [u8; BUFFER]) -> Result<[u8; BUFFER]> {
        // SAFETY: both ioctls get a buffer of the length encoded in the request.
        unsafe {
            if libc::ioctl(self.file.as_raw_fd(), HIDIOCSFEATURE, buf.as_mut_ptr()) < 0 {
                bail!("HIDIOCSFEATURE: {}", std::io::Error::last_os_error());
            }
            std::thread::sleep(self.settle);
            let mut reply = [0u8; BUFFER];
            if libc::ioctl(self.file.as_raw_fd(), HIDIOCGFEATURE, reply.as_mut_ptr()) < 0 {
                bail!("HIDIOCGFEATURE: {}", std::io::Error::last_os_error());
            }
            Ok(reply)
        }
    }

    fn zone_count(&self) -> usize {
        feature_report(&[CMD_REPORT, 0x02])
            .and_then(|r| self.transfer(r))
            .ok()
            .map(|cfg| cfg[6] as usize)
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_ZONES)
    }

    fn set(&self, rgb: [u8; 3], zones: &[u8]) -> Result<()> {
        for chunk in zones.chunks(MAX_PER_PACKET) {
            self.transfer(color_report(rgb, chunk)?)?;
        }
        Ok(())
    }
}

/// Tracks what the hardware shows so unchanged segments are not re-sent.
#[derive(Default)]
struct Shown(Vec<[u8; 3]>);

impl Shown {
    fn changed(&mut self, segments: &[Segment]) -> Vec<(usize, [u8; 3])> {
        if self.0.len() != segments.len() {
            self.0 = vec![[0; 3]; segments.len()];
            return segments
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    self.0[i] = to_rgb8(s.color);
                    (i, self.0[i])
                })
                .collect();
        }
        let mut out = Vec::new();
        for (i, s) in segments.iter().enumerate() {
            let new = to_rgb8(s.color);
            let old = self.0[i];
            let diff = (0..3).map(|c| new[c].abs_diff(old[c])).max().unwrap_or(0);
            if diff >= 6 || (new == [0; 3] && old != new) {
                self.0[i] = new;
                out.push((i, new));
            }
        }
        out
    }
}

/// What the renderer publishes for the LED thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct LedState {
    pub palette: Palette,
    pub signals: Signals,
    pub dark: bool,
}

/// The Omarchy theme accent, matching what an idle lighting daemon shows.
fn theme_accent() -> [u8; 3] {
    let home = std::env::var("HOME").unwrap_or_default();
    std::fs::read_to_string(format!(
        "{home}/.local/state/omarchy/current/theme/colors.toml"
    ))
    .ok()
    .and_then(|t| parse_accent(&t))
    .unwrap_or([122, 162, 247])
}

fn parse_accent(toml: &str) -> Option<[u8; 3]> {
    let line = toml
        .lines()
        .find(|l| l.trim_start().starts_with("accent"))?;
    let hex = line.split('"').nth(1)?.strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// Background LED writer. Dropping it restores the theme accent.
pub struct LedThread {
    state: Arc<Mutex<LedState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LedThread {
    pub fn spawn(initial: LedState) -> Result<Self> {
        let elc = Elc::open(Duration::from_millis(15))?;
        let zones = elc.zone_count();
        log::info!("ambilight: {zones} zones");
        let state = Arc::new(Mutex::new(initial));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, flag) = (state.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            let mut shown = Shown::default();
            let mut failures = 0;
            let mut refreshed = Instant::now();
            while !flag.load(Ordering::Relaxed) {
                let started = Instant::now();
                // Another daemon may have overwritten the LEDs since.
                if refreshed.elapsed() > Duration::from_secs(3) {
                    shown = Shown::default();
                    refreshed = started;
                }
                let s = *shared.lock().unwrap_or_else(|e| e.into_inner());
                let mut segments = compute_segments(zones, &s.palette, s.signals);
                if s.dark {
                    segments.iter_mut().for_each(|g| g.color = [0.0; 3]);
                }
                for (i, rgb) in shown.changed(&segments) {
                    match elc.set(rgb, &segments[i].zones) {
                        Ok(()) => failures = 0,
                        Err(e) => {
                            failures += 1;
                            log::warn!("ambilight: {e:#}");
                            shown = Shown::default();
                        }
                    }
                }
                if failures > 10 {
                    log::error!("ambilight: giving up after repeated USB errors");
                    return;
                }
                std::thread::sleep(Duration::from_millis(80).saturating_sub(started.elapsed()));
            }
            let all: Vec<u8> = (0..zones.min(255) as u8).collect();
            if let Err(e) = elc.set(theme_accent(), &all) {
                log::warn!("ambilight: restoring accent: {e:#}");
            }
        });
        Ok(Self {
            state,
            stop,
            handle: Some(handle),
        })
    }

    pub fn publish(&self, s: LedState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }
}

impl Drop for LedThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn test_signals(t: f32) -> Signals {
    let beat = (-6.0 * (t % 0.5)).exp();
    Signals {
        time: t * 4.0,
        level: 0.8,
        beat,
        stereo_width: 0.6,
        gpu_temp_norm: 0.3,
    }
}

pub fn test_sweep(palette: &Palette, duration: Duration, dry_run: bool) -> Result<()> {
    if dry_run {
        for seg in compute_segments(DEFAULT_ZONES, palette, test_signals(0.0)) {
            let report = color_report(to_rgb8(seg.color), &seg.zones)?;
            let hex: Vec<String> = report.iter().map(|b| format!("{b:02x}")).collect();
            println!("{}", hex.join(" "));
        }
        return Ok(());
    }
    let leds = LedThread::spawn(LedState {
        palette: *palette,
        ..Default::default()
    })?;
    let start = Instant::now();
    while start.elapsed() < duration {
        leds.publish(LedState {
            palette: *palette,
            signals: test_signals(start.elapsed().as_secs_f32()),
            dark: false,
        });
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(leds);
    println!("ambilight test finished; theme accent restored");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_framing() {
        assert_eq!(HIDIOCSFEATURE, 0xC022_4806);
        assert_eq!(HIDIOCGFEATURE, 0xC022_4807);
        let r = color_report([1, 2, 3], &[7, 8]).unwrap();
        assert_eq!(r.len(), 1 + 33);
        assert_eq!(&r[..10], &[0x00, 0x03, 0x27, 1, 2, 3, 0, 2, 7, 8]);
        assert!(r[10..].iter().all(|b| *b == 0));
        let full: Vec<u8> = (0..25).collect();
        assert_eq!(color_report([9; 3], &full).unwrap()[BUFFER - 2], 24);
        assert!(color_report([0; 3], &[0; 26]).is_err());
        assert!(color_report([0; 3], &[]).is_err());
        assert!(feature_report(&[0; 33]).is_err());
    }

    #[test]
    fn segments_cover_every_zone_once() {
        for n in [1, 6, 7, 71, 200] {
            let segs = compute_segments(n, &Palette::default(), test_signals(1.3));
            let zones: Vec<u8> = segs.iter().flat_map(|s| s.zones.clone()).collect();
            assert_eq!(zones, (0..n as u8).collect::<Vec<_>>(), "{n} zones");
            assert!(segs.iter().all(|s| !s.zones.is_empty()));
        }
    }

    #[test]
    fn heat_shifts_toward_red() {
        let p = Palette {
            low: [0.0, 0.0, 1.0],
            mid: [0.0, 0.0, 1.0],
            high: [0.0, 0.0, 1.0],
            beat: [1.0; 3],
        };
        let at = |t| {
            compute_segments(
                71,
                &p,
                Signals {
                    gpu_temp_norm: t,
                    level: 1.0,
                    ..Default::default()
                },
            )[0]
            .color
        };
        assert!(at(1.0)[0] > at(0.3)[0] + 0.5);
    }

    #[test]
    fn unchanged_segments_are_not_resent() {
        let segs = compute_segments(71, &Palette::default(), Signals::default());
        let mut shown = Shown::default();
        assert_eq!(shown.changed(&segs).len(), 7);
        assert!(shown.changed(&segs).is_empty());
    }

    #[test]
    fn accent_parsing() {
        assert_eq!(
            parse_accent("accent = \"#7aa2f7\"\n"),
            Some([0x7a, 0xa2, 0xf7])
        );
        assert_eq!(parse_accent("background = \"#000000\""), None);
    }
}
