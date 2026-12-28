//! RTP parsing, L16 unpacking and reordering.

use anyhow::{bail, Result};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// Splits a datagram into header and payload, honouring CSRCs, extension and padding.
pub fn parse_rtp(data: &[u8]) -> Result<(RtpHeader, &[u8])> {
    if data.len() < 12 {
        bail!("RTP packet too short");
    }
    if data[0] >> 6 != 2 {
        bail!("not RTP version 2");
    }
    let header = RtpHeader {
        marker: data[1] & 0x80 != 0,
        payload_type: data[1] & 0x7f,
        sequence: u16::from_be_bytes([data[2], data[3]]),
        timestamp: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
        ssrc: u32::from_be_bytes([data[8], data[9], data[10], data[11]]),
    };
    let mut start = 12 + 4 * usize::from(data[0] & 0x0f);
    if data[0] & 0x10 != 0 {
        let Some(ext) = data.get(start..start + 4) else { bail!("truncated RTP extension") };
        start += 4 + 4 * usize::from(u16::from_be_bytes([ext[2], ext[3]]));
    }
    let mut end = data.len();
    if data[0] & 0x20 != 0 {
        let pad = usize::from(data[end - 1]);
        if pad == 0 || pad > end {
            bail!("bad RTP padding");
        }
        end -= pad;
    }
    if start > end {
        bail!("truncated RTP packet");
    }
    Ok((header, &data[start..end]))
}

/// Converts big-endian PCM L16 into interleaved stereo samples; mono is duplicated.
pub fn unpack_l16(payload: &[u8], channels: u8) -> Result<Vec<i16>> {
    let frame = 2 * usize::from(channels);
    if !matches!(channels, 1 | 2) || payload.len() % frame != 0 {
        bail!("L16 payload of {} bytes does not hold whole {channels}-channel frames", payload.len());
    }
    let samples = payload.chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]]));
    Ok(if channels == 1 {
        samples.flat_map(|s| [s, s]).collect()
    } else {
        samples.collect()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    pub header: RtpHeader,
    /// Interleaved stereo; serialize with [`to_le_bytes`].
    pub samples: Vec<i16>,
}

/// Decodes one unencrypted L16 RTP datagram.
pub fn decode_rtp_audio_packet(data: &[u8], channels: u8) -> Result<AudioFrame> {
    let (header, payload) = parse_rtp(data)?;
    Ok(AudioFrame { header, samples: unpack_l16(payload, channels)? })
}

pub fn to_le_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// How far a later packet may queue up before a gap is declared lost.
pub const WINDOW: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub enum Slot<T> {
    Packet(T),
    Lost,
}

/// Restores sequence order.
#[derive(Debug)]
pub struct Reorder<T> {
    next: Option<u64>,
    pending: BTreeMap<u64, T>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Pushed<T> {
    pub ready: Vec<Slot<T>>,
    /// Newly detected gap as (first sequence, count), worth a retransmit request.
    pub missing: Option<(u16, u16)>,
}

impl<T> Default for Reorder<T> {
    fn default() -> Self {
        Self { next: None, pending: BTreeMap::new() }
    }
}

impl<T> Reorder<T> {
    pub fn reset(&mut self) {
        self.next = None;
        self.pending.clear();
    }

    /// Discards queued packets and anything older than `sequence` (used by FLUSH).
    pub fn expect(&mut self, sequence: u16) {
        self.pending.clear();
        self.next = Some((1 << 32) + u64::from(sequence));
    }

    pub fn push(&mut self, sequence: u16, item: T) -> Pushed<T> {
        let mut out = Pushed { ready: Vec::new(), missing: None };
        // Offset so that early reordering cannot underflow.
        let next = *self.next.get_or_insert((1 << 32) + u64::from(sequence));
        let delta = sequence.wrapping_sub(next as u16) as i16;
        if delta < 0 {
            return out;
        }
        if delta > 1000 {
            self.reset();
            return self.push(sequence, item);
        }
        let position = next + delta as u64;
        let highest = self.pending.keys().next_back().map_or(next, |k| k + 1);
        if position > highest {
            out.missing = Some((highest as u16, (position - highest) as u16));
        }
        self.pending.insert(position, item);

        let mut next = next;
        loop {
            if let Some(item) = self.pending.remove(&next) {
                out.ready.push(Slot::Packet(item));
            } else if self.pending.keys().next_back().is_some_and(|&last| last - next >= WINDOW as u64) {
                out.ready.push(Slot::Lost);
            } else {
                break;
            }
            next += 1;
        }
        self.next = Some(next);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, 0xe0];
        p.extend(seq.to_be_bytes());
        p.extend(0x01020304u32.to_be_bytes());
        p.extend(0xdeadbeefu32.to_be_bytes());
        p.extend_from_slice(payload);
        p
    }

    #[test]
    fn header_and_big_endian_stereo() {
        let frame = decode_rtp_audio_packet(&packet(513, &[0x01, 0x02, 0xff, 0xfe, 0x80, 0x00, 0x7f, 0xff]), 2).unwrap();
        assert_eq!(
            frame.header,
            RtpHeader { marker: true, payload_type: 96, sequence: 513, timestamp: 0x01020304, ssrc: 0xdeadbeef }
        );
        assert_eq!(frame.samples, [0x0102, -2, i16::MIN, i16::MAX]);
        assert_eq!(to_le_bytes(&frame.samples), [0x02, 0x01, 0xfe, 0xff, 0x00, 0x80, 0xff, 0x7f]);
    }

    #[test]
    fn mono_is_duplicated_and_ragged_rejected() {
        assert_eq!(unpack_l16(&[0, 5], 1).unwrap(), [5, 5]);
        assert!(unpack_l16(&[0, 5], 2).is_err());
        assert!(unpack_l16(&[0], 1).is_err());
    }

    #[test]
    fn csrc_extension_and_padding() {
        let mut p = packet(1, &[]);
        p[0] = 0x80 | 0x20 | 0x10 | 1;
        p.extend([0; 4]); // CSRC
        p.extend([0, 0, 0, 1, 9, 9, 9, 9]); // extension
        p.extend([0xaa, 0xbb, 0, 2]); // payload + 2 bytes padding
        assert_eq!(parse_rtp(&p).unwrap().1, [0xaa, 0xbb]);
        assert!(parse_rtp(&p[..15]).is_err());
        assert!(parse_rtp(&[0; 12]).is_err());
        assert!(parse_rtp(&[0x80; 4]).is_err());
    }

    #[test]
    fn reorders_across_wraparound() {
        let mut r = Reorder::default();
        assert_eq!(r.push(65534, 0).ready, [Slot::Packet(0)]);
        let gap = r.push(0, 2);
        assert_eq!((gap.ready.len(), gap.missing), (0, Some((65535, 1))));
        assert_eq!(r.push(65535, 1).ready, [Slot::Packet(1), Slot::Packet(2)]);
        assert!(r.push(65535, 9).ready.is_empty(), "duplicate dropped");
    }

    #[test]
    fn gives_up_on_lost_packets() {
        let mut r = Reorder::default();
        r.push(10, 10);
        let mut ready = Vec::new();
        for seq in 12..=12 + WINDOW as u16 {
            ready.extend(r.push(seq, seq).ready);
        }
        assert_eq!(ready[0], Slot::Lost);
        assert_eq!(ready[1], Slot::Packet(12));
        assert_eq!(ready.len(), WINDOW + 2);
    }
}
