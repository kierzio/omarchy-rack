//! The SDP subset sent in RAOP `ANNOUNCE` requests.

use anyhow::{bail, Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlacParams {
    pub frame_length: u32,
    pub compatible_version: u8,
    pub bit_depth: u8,
    pub pb: u8,
    pub mb: u8,
    pub kb: u8,
    pub channels: u8,
    pub max_run: u16,
    pub max_frame_bytes: u32,
    pub avg_bit_rate: u32,
    pub sample_rate: u32,
}

impl AlacParams {
    /// Parses the eleven numbers following the payload type in `a=fmtp`.
    pub fn parse(params: &str) -> Result<Self> {
        let v: Vec<u32> = params
            .split_whitespace()
            .map(|n| n.parse().with_context(|| format!("bad fmtp value {n:?}")))
            .collect::<Result<_>>()?;
        if v.len() != 11 {
            bail!("ALAC fmtp needs 11 values, got {}", v.len());
        }
        let p = Self {
            frame_length: v[0],
            compatible_version: u8::try_from(v[1])?,
            bit_depth: u8::try_from(v[2])?,
            pb: u8::try_from(v[3])?,
            mb: u8::try_from(v[4])?,
            kb: u8::try_from(v[5])?,
            channels: u8::try_from(v[6])?,
            max_run: u16::try_from(v[7])?,
            max_frame_bytes: v[8],
            avg_bit_rate: v[9],
            sample_rate: v[10],
        };
        // These bound allocations and the decoder's assumptions.
        if !(1..=16384).contains(&p.frame_length) {
            bail!("unsupported ALAC frame length {}", p.frame_length);
        }
        if !matches!(p.bit_depth, 16 | 24) {
            bail!("unsupported ALAC bit depth {}", p.bit_depth);
        }
        if !(1..=16).contains(&p.kb) {
            bail!("unsupported ALAC rice limit {}", p.kb);
        }
        Ok(p)
    }

    pub fn to_fmtp(&self) -> String {
        format!(
            "{} {} {} {} {} {} {} {} {} {} {}",
            self.frame_length, self.compatible_version, self.bit_depth, self.pb, self.mb, self.kb,
            self.channels, self.max_run, self.max_frame_bytes, self.avg_bit_rate, self.sample_rate
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Codec {
    L16,
    Alac(AlacParams),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamConfig {
    pub payload_type: u8,
    pub codec: Codec,
    pub sample_rate: u32,
    pub channels: u8,
    /// RSA-wrapped AES key, if the stream is encrypted.
    pub rsa_aes_key: Option<Vec<u8>>,
    pub aes_iv: Option<[u8; 16]>,
}

pub fn parse(sdp: &str) -> Result<StreamConfig> {
    let mut payload_type = None;
    let (mut rtpmap, mut fmtp, mut key, mut iv) = (None, None, None, None);
    let mut in_audio = false;

    for line in sdp.lines().map(str::trim) {
        if let Some(media) = line.strip_prefix("m=") {
            in_audio = media.starts_with("audio ") && payload_type.is_none();
            if in_audio {
                let pt = media.split_whitespace().nth(3).context("m= line lacks a payload type")?;
                payload_type = Some(pt.parse::<u8>().context("bad payload type")?);
            }
            continue;
        }
        let Some(attribute) = line.strip_prefix("a=") else { continue };
        let Some((name, value)) = attribute.split_once(':') else { continue };
        if !in_audio {
            continue;
        }
        match name {
            "rtpmap" | "fmtp" => {
                let (pt, rest) = value.split_once(char::is_whitespace).context("short rtpmap/fmtp")?;
                if pt.parse::<u8>().ok() == payload_type {
                    let slot = if name == "rtpmap" { &mut rtpmap } else { &mut fmtp };
                    *slot = Some(rest.trim().to_string());
                }
            }
            "rsaaeskey" => key = Some(super::crypto::decode_base64(value)?),
            "aesiv" => {
                let bytes = super::crypto::decode_base64(value)?;
                iv = Some(<[u8; 16]>::try_from(bytes).ok().context("aesiv must be 16 bytes")?);
            }
            "fpaeskey" => bail!("FairPlay encryption is not supported"),
            _ => {}
        }
    }

    let payload_type = payload_type.context("no audio media section")?;
    // RFC 3551 static payload types may omit rtpmap.
    let rtpmap = match (rtpmap, payload_type) {
        (Some(map), _) => map,
        (None, 10) => "L16/44100/2".into(),
        (None, 11) => "L16/44100/1".into(),
        (None, _) => bail!("no rtpmap for the audio payload"),
    };
    if key.is_some() != iv.is_some() {
        bail!("rsaaeskey and aesiv must appear together");
    }

    let mut parts = rtpmap.split('/');
    let encoding = parts.next().unwrap_or_default();
    let (codec, sample_rate, channels) = if encoding.eq_ignore_ascii_case("AppleLossless") {
        let p = AlacParams::parse(&fmtp.context("AppleLossless needs an fmtp line")?)?;
        let (rate, channels) = (p.sample_rate, p.channels);
        (Codec::Alac(p), rate, channels)
    } else if encoding.eq_ignore_ascii_case("L16") {
        let rate = parts.next().context("L16 needs a sample rate")?.parse()?;
        let channels = parts.next().map_or(Ok(1), str::parse::<u8>)?;
        (Codec::L16, rate, channels)
    } else {
        bail!("unsupported codec {encoding:?}");
    };

    if !(8_000..=192_000).contains(&sample_rate) {
        bail!("unsupported sample rate {sample_rate}");
    }
    if !matches!(channels, 1 | 2) {
        bail!("unsupported channel count {channels}");
    }
    Ok(StreamConfig { payload_type, codec, sample_rate, channels, rsa_aes_key: key, aes_iv: iv })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALAC: &str = "v=0\r\no=iTunes 1 0 IN IP4 10.0.0.2\r\ns=iTunes\r\nc=IN IP4 10.0.0.3\r\nt=0 0\r\n\
        m=audio 0 RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n";

    #[test]
    fn parses_alac_fmtp() {
        let s = parse(ALAC).unwrap();
        assert_eq!((s.payload_type, s.sample_rate, s.channels), (96, 44100, 2));
        let Codec::Alac(p) = s.codec else { panic!("not ALAC") };
        assert_eq!((p.frame_length, p.bit_depth, p.pb, p.mb, p.kb, p.max_run), (352, 16, 40, 10, 14, 255));
        assert_eq!(p.to_fmtp(), "352 0 16 40 10 14 2 255 0 0 44100");
        assert!(s.rsa_aes_key.is_none());
    }

    #[test]
    fn parses_l16_and_key_material() {
        let sdp = "m=audio 0 RTP/AVP 97\na=rtpmap:97 L16/48000/2\na=rsaaeskey:AAECAw\na=aesiv:AAECAwQFBgcICQoLDA0ODw\n";
        let s = parse(sdp).unwrap();
        assert_eq!((s.codec, s.sample_rate, s.channels), (Codec::L16, 48000, 2));
        assert_eq!(s.rsa_aes_key.unwrap(), [0, 1, 2, 3]);
        assert_eq!(s.aes_iv.unwrap()[15], 15);
    }

    #[test]
    fn static_payload_types_need_no_rtpmap() {
        let stereo = parse("m=audio 0 RTP/AVP 10\nb=AS:1411\n").unwrap();
        assert_eq!((stereo.codec, stereo.sample_rate, stereo.channels), (Codec::L16, 44100, 2));
        assert_eq!(parse("m=audio 0 RTP/AVP 11\n").unwrap().channels, 1);
    }

    #[test]
    fn rejects_unsupported() {
        for sdp in [
            "",
            "m=audio 0 RTP/AVP 96\n",
            "m=audio 0 RTP/AVP 96\na=rtpmap:96 mpeg4-generic/44100/2\n",
            "m=audio 0 RTP/AVP 96\na=rtpmap:96 AppleLossless\n",
            "m=audio 0 RTP/AVP 96\na=rtpmap:96 AppleLossless\na=fmtp:96 1 2 3\n",
            "m=audio 0 RTP/AVP 96\na=rtpmap:96 AppleLossless\na=fmtp:96 999999999 0 16 40 10 14 2 255 0 0 44100\n",
            "m=audio 0 RTP/AVP 96\na=rtpmap:96 L16/44100/6\n",
            "m=audio 0 RTP/AVP 96\na=rtpmap:96 L16/44100/2\na=aesiv:AAECAwQFBgcICQoLDA0ODw\n",
        ] {
            assert!(parse(sdp).is_err(), "{sdp:?}");
        }
    }
}
