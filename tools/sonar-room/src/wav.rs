//! Minimal RIFF/WAVE reading and writing.

use std::path::Path;

use anyhow::{bail, ensure, Context, Result};

pub struct Wav {
    pub sample_rate: u32,
    /// One vector per channel.
    pub channels: Vec<Vec<f32>>,
}

/// Write 32-bit float WAV. All channels must have the same length.
pub fn write(path: &Path, sample_rate: u32, channels: &[&[f32]]) -> Result<()> {
    let n = channels.first().map_or(0, |c| c.len());
    ensure!(
        !channels.is_empty() && channels.iter().all(|c| c.len() == n),
        "channels must have equal length"
    );
    let block = 4 * channels.len() as u32;
    let data = block * n as u32;
    let mut out = Vec::with_capacity(data as usize + 58);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(data + 50).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&18u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    out.extend_from_slice(&(channels.len() as u16).to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * block).to_le_bytes());
    out.extend_from_slice(&(block as u16).to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for i in 0..n {
        for c in channels {
            out.extend_from_slice(&c[i].to_le_bytes());
        }
    }
    std::fs::write(path, out).with_context(|| format!("writing {}", path.display()))
}

pub fn read(path: &Path) -> Result<Wav> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&bytes).with_context(|| format!("parsing {}", path.display()))
}

fn parse(bytes: &[u8]) -> Result<Wav> {
    ensure!(
        bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "not a WAV file"
    );
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut format = None;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32_at(bytes, at + 4) as usize;
        let rest = &bytes[at + 8..];
        // A recorder stopped mid-stream may leave the data size at 0 or too big.
        let body = if id == b"data" && (size == 0 || size > rest.len()) {
            rest
        } else {
            &rest[..size.min(rest.len())]
        };
        if id == b"fmt " {
            ensure!(body.len() >= 16, "short fmt chunk");
            let mut tag = u16_at(body, 0);
            if tag == 0xFFFE && body.len() >= 26 {
                tag = u16_at(body, 24);
            }
            format = Some((
                tag,
                u16_at(body, 2) as usize,
                u32_at(body, 4),
                u16_at(body, 14),
            ));
        } else if id == b"data" {
            let (tag, count, sample_rate, bits) = format.context("data before fmt")?;
            ensure!((1..=64).contains(&count), "bad channel count");
            let width = bits as usize / 8;
            let decode: fn(&[u8]) -> f32 = match (tag, bits) {
                (1, 16) => |s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32_768.0,
                (1, 24) => {
                    |s| (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 / 8_388_608.0
                }
                (1, 32) => {
                    |s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0
                }
                (3, 32) => |s| f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
                (3, 64) => {
                    |s| f64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]) as f32
                }
                _ => bail!("unsupported WAV encoding (format {tag}, {bits} bit)"),
            };
            let mut channels = vec![Vec::with_capacity(body.len() / (width * count)); count];
            for frame in body.chunks_exact(width * count) {
                for (c, s) in channels.iter_mut().zip(frame.chunks_exact(width)) {
                    c.push(decode(s));
                }
            }
            return Ok(Wav {
                sample_rate,
                channels,
            });
        }
        at += 8 + size + (size & 1);
    }
    bail!("no data chunk")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_round_trip_and_unterminated_data() {
        let path = std::env::temp_dir().join(format!("sonar-room-wav-{}", std::process::id()));
        let (l, r) = (vec![0.5f32, -1.0, 0.25], vec![0.0f32, 1.0, -0.5]);
        write(&path, 48_000, &[&l, &r]).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let w = read(&path).unwrap();
        assert_eq!((w.sample_rate, w.channels), (48_000, vec![l.clone(), r]));
        let data = bytes.windows(4).position(|w| w == b"data").unwrap();
        bytes[data + 4..data + 8].fill(0);
        assert_eq!(parse(&bytes).unwrap().channels[0], l);
        std::fs::remove_file(path).unwrap();
        assert!(parse(b"junk").is_err());
    }
}
