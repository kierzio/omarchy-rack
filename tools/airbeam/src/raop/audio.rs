//! Codec decoding, volume and the playback sink.

use super::sdp::{Codec, StreamConfig};
use super::session::Cipher;
use super::{crypto, rtp};
use crate::proc::ChildGuard;
use anyhow::{anyhow, Context, Result};
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Arc;

pub struct Decoder {
    channels: u8,
    /// The fmtp parameters and the decoder built from them.
    alac: Option<(String, alac::Decoder)>,
    cipher: Option<Cipher>,
    frames_per_packet: usize,
}

impl Decoder {
    pub fn new(stream: &StreamConfig, cipher: Option<Cipher>) -> Result<Self> {
        let (alac, frames_per_packet) = match &stream.codec {
            Codec::L16 => (None, 352),
            Codec::Alac(p) => {
                let fmtp = p.to_fmtp();
                let decoder = alac::Decoder::new(stream_info(&fmtp)?);
                (Some((fmtp, decoder)), p.frame_length as usize)
            }
        };
        Ok(Self { channels: stream.channels, alac, cipher, frames_per_packet })
    }

    /// Stereo samples of silence standing in for one lost packet.
    pub fn silence(&self) -> Vec<i16> {
        vec![0; self.frames_per_packet * 2]
    }

    /// Turns one RTP payload into interleaved stereo samples.
    pub fn decode(&mut self, payload: &mut [u8]) -> Result<Vec<i16>> {
        if let Some((key, iv)) = &self.cipher {
            crypto::decrypt_payload(key, iv, payload);
        }
        let channels = self.channels;
        let Some((fmtp, decoder)) = &mut self.alac else {
            let samples = rtp::unpack_l16(payload, channels)?;
            self.frames_per_packet = samples.len() / 2;
            return Ok(samples);
        };
        let mut out = vec![0i32; decoder.stream_info().max_samples_per_packet() as usize];
        // The decoder asserts on some malformed input, which arrives from the network.
        let decoded = catch_unwind(AssertUnwindSafe(|| {
            decoder.decode_packet(payload, &mut out).map(<[i32]>::len)
        }));
        match decoded {
            Ok(Ok(len)) => {
                // i32 output is left-aligned whatever the source depth.
                let samples = out[..len].iter().map(|&s| (s >> 16) as i16);
                Ok(if channels == 1 {
                    samples.flat_map(|s| [s, s]).collect()
                } else {
                    samples.collect()
                })
            }
            Ok(Err(e)) => Err(anyhow!("ALAC: {e}")),
            Err(_) => {
                // Its internal state is suspect after unwinding.
                *decoder = alac::Decoder::new(stream_info(fmtp)?);
                Err(anyhow!("ALAC decoder rejected a malformed packet"))
            }
        }
    }
}

fn stream_info(fmtp: &str) -> Result<alac::StreamInfo> {
    alac::StreamInfo::from_sdp_format_parameters(fmtp).map_err(|e| anyhow!("ALAC parameters: {e}"))
}

/// RAOP volume: -30..0 dB, with -144 meaning mute.
#[derive(Debug, Clone)]
pub struct Volume(Arc<AtomicU32>);

impl Default for Volume {
    fn default() -> Self {
        Self(Arc::new(AtomicU32::new(1f32.to_bits())))
    }
}

impl Volume {
    pub fn set_db(&self, db: f32) {
        let gain = if db.is_nan() || db <= -144.0 {
            0.0
        } else {
            10f32.powf(db.min(0.0) / 20.0)
        };
        self.0.store(gain.to_bits(), Ordering::Relaxed);
    }

    pub fn gain(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }

    pub fn apply(&self, samples: &mut [i16]) {
        let gain = self.gain();
        if gain < 1.0 {
            for s in samples {
                *s = (f32::from(*s) * gain) as i16;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum SinkKind {
    PipeWire,
    File(PathBuf),
}

/// Writes PCM on its own thread so a stalled player cannot block the network.
pub struct Sink {
    queue: SyncSender<Vec<u8>>,
}

impl Sink {
    /// Accepts s16le stereo at `rate`. Closing happens when the sink is dropped.
    pub fn open(kind: &SinkKind, rate: u32) -> Result<Self> {
        let (mut writer, child): (Box<dyn Write + Send>, Option<ChildGuard>) = match kind {
            SinkKind::File(path) => (
                Box::new(std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?),
                None,
            ),
            SinkKind::PipeWire => {
                let mut command = Command::new("pw-cat");
                command
                    .args(["--playback", "--raw", "--format", "s16", "--channels", "2"])
                    .args(["--rate", &rate.to_string(), "--latency", "100ms", "-"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null());
                let mut child = ChildGuard::spawn(&mut command).context("starting pw-cat (is PipeWire installed?)")?;
                let stdin = child.0.stdin.take().context("pw-cat has no stdin")?;
                (Box::new(stdin), Some(child))
            }
        };
        // Roughly eight seconds, well above a sender's two-second lead.
        let (queue, packets) = sync_channel::<Vec<u8>>(1024);
        std::thread::Builder::new().name("airbeam-sink".into()).spawn(move || {
            for packet in packets {
                if let Err(e) = writer.write_all(&packet) {
                    eprintln!("airplay: playback stopped: {e}");
                    break;
                }
            }
            drop(writer);
            drop(child);
        })?;
        Ok(Self { queue })
    }

    /// Returns false once the player has gone away.
    pub fn play(&self, samples: &[i16]) -> bool {
        match self.queue.try_send(rtp::to_le_bytes(samples)) {
            Ok(()) | Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::raop::sdp;

    /// Builds an uncompressed ("escape") stereo ALAC frame.
    pub fn verbatim_alac_frame(samples: &[i16]) -> Vec<u8> {
        let mut bits = Vec::new();
        let mut put = |value: u32, width: u32| {
            for i in (0..width).rev() {
                bits.push((value >> i) & 1 == 1);
            }
        };
        put(1, 3); // channel pair element
        put(0, 4); // instance tag
        put(0, 12); // unused
        put(1, 1); // explicit sample count follows
        put(0, 2); // no wasted bytes
        put(1, 1); // uncompressed
        put((samples.len() / 2) as u32, 32);
        for &s in samples {
            put(u32::from(s as u16), 16);
        }
        put(7, 3); // end
        bits.chunks(8)
            .map(|c| c.iter().enumerate().fold(0u8, |b, (i, &v)| b | (u8::from(v) << (7 - i))))
            .collect()
    }

    fn alac_stream() -> StreamConfig {
        sdp::parse("m=audio 0 RTP/AVP 96\na=rtpmap:96 AppleLossless\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\n").unwrap()
    }

    #[test]
    fn decodes_alac_and_survives_garbage() {
        let mut decoder = Decoder::new(&alac_stream(), None).unwrap();
        let samples = [1i16, -1, 1000, -1000, i16::MAX, i16::MIN];
        assert_eq!(decoder.decode(&mut verbatim_alac_frame(&samples)).unwrap(), samples);

        let mut oversized = verbatim_alac_frame(&[0; 2]);
        oversized[2] |= 0x1f; // absurd sample count
        for mut junk in [oversized, vec![0xff; 64], vec![0x20, 0, 0x10, 0xff, 0xff], vec![]] {
            let _ = decoder.decode(&mut junk);
        }
        assert_eq!(decoder.decode(&mut verbatim_alac_frame(&samples)).unwrap(), samples);
    }

    #[test]
    fn volume_scales_and_mutes() {
        let v = Volume::default();
        let mut s = [1000i16, -1000];
        v.apply(&mut s);
        assert_eq!(s, [1000, -1000]);
        v.set_db(-20.0);
        v.apply(&mut s);
        assert_eq!(s, [100, -100]);
        v.set_db(-144.0);
        v.apply(&mut s);
        assert_eq!(s, [0, 0]);
        v.set_db(f32::INFINITY);
        assert_eq!(v.gain(), 1.0);
    }
}
