//! Encoder probing and the capture pipelines.
//!
//! Two pipelines exist:
//! * **JPEG** - `grim -t jpeg`, one image per frame. Works everywhere.
//! * **H.264** - `grim -t ppm` piped as raw video into `ffmpeg` (NVENC, or
//!   x264 as a fallback), muxed to fragmented MP4 with one frame per fragment.

use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Video encoders we care about, in order of preference.
pub const KNOWN_ENCODERS: [&str; 4] = ["av1_nvenc", "hevc_nvenc", "h264_nvenc", "libx264"];

/// Upper bound on a single MP4 box, to reject a corrupt stream early.
const MAX_BOX: usize = 32 * 1024 * 1024;

/// Extracts the known encoder names listed by `ffmpeg -encoders`.
pub fn parse_encoders(output: &str) -> Vec<&'static str> {
    let listed: Vec<&str> = output
        .lines()
        .skip_while(|l| !l.trim_start().starts_with("------"))
        .skip(1)
        .filter_map(|l| {
            let mut cols = l.split_whitespace();
            let flags = cols.next()?;
            let name = cols.next()?;
            flags.starts_with('V').then_some(name)
        })
        .collect();
    KNOWN_ENCODERS
        .into_iter()
        .filter(|k| listed.contains(k))
        .collect()
}

/// H.264 encoders usable for streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Encoder {
    Nvenc,
    X264,
}

impl H264Encoder {
    pub fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::X264 => "libx264",
        }
    }

    fn codec_args(self) -> &'static [&'static str] {
        match self {
            Self::Nvenc => &[
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-zerolatency",
                "1",
                "-delay",
                "0",
                "-rc",
                "vbr",
                "-cq",
                "23",
                "-forced-idr",
                "1",
            ],
            Self::X264 => &["-preset", "ultrafast", "-tune", "zerolatency", "-crf", "23"],
        }
    }
}

/// Result of probing this machine.
#[derive(Debug, Clone, Default)]
pub struct Probe {
    /// Known encoders compiled into ffmpeg.
    pub listed: Vec<&'static str>,
    /// The subset that successfully encoded a test frame.
    pub working: Vec<&'static str>,
    pub gpus: Vec<String>,
    /// Helper programs found on `PATH`.
    pub tools: Vec<(&'static str, bool)>,
}

impl Probe {
    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|(n, found)| *n == name && *found)
    }

    /// Best H.264 encoder that actually works, if capture is also possible.
    pub fn h264(&self) -> Option<H264Encoder> {
        [H264Encoder::Nvenc, H264Encoder::X264]
            .into_iter()
            .find(|e| self.working.contains(&e.name()))
    }
}

pub fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(program).is_file()))
}

async fn stdout_of(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().await.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn encoder_works(name: &str) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg("color=size=640x360:rate=30:duration=0.1")
        .args(["-pix_fmt", "yuv420p", "-c:v", name, "-f", "null", "-"])
        .stdin(Stdio::null())
        .output()
        .await
        .is_ok_and(|o| o.status.success())
}

pub async fn probe() -> Probe {
    let listed = stdout_of("ffmpeg", &["-hide_banner", "-encoders"])
        .await
        .map(|s| parse_encoders(&s))
        .unwrap_or_default();
    let mut working = Vec::new();
    for name in &listed {
        if encoder_works(name).await {
            working.push(*name);
        }
    }
    let gpus = stdout_of("nvidia-smi", &["-L"])
        .await
        .map(|s| {
            s.lines()
                .filter_map(|l| l.split(" (UUID").next().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let tools = [
        "hyprctl",
        "grim",
        "ffmpeg",
        "wtype",
        "ydotool",
        "wf-recorder",
        "wl-screenrec",
    ]
    .into_iter()
    .map(|t| (t, on_path(t)))
    .collect();
    Probe {
        listed,
        working,
        gpus,
        tools,
    }
}

/// What and how to capture.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureConfig {
    pub output: String,
    /// `grim -s` factor: image pixels per logical pixel.
    pub grim_scale: f64,
    pub quality: u8,
}

impl CaptureConfig {
    pub fn grim_args(&self, format: &str) -> Vec<String> {
        let mut args: Vec<String> = ["-c", "-o", &self.output, "-t", format, "-s"]
            .map(String::from)
            .to_vec();
        args.push(format!("{:.4}", self.grim_scale));
        if format == "jpeg" {
            args.extend(["-q".into(), self.quality.to_string()]);
        }
        args.push("-".into());
        args
    }

    /// Captures one frame in the given grim format.
    pub async fn grab(&self, format: &str) -> Result<Vec<u8>> {
        let out = Command::new("grim")
            .args(self.grim_args(format))
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .context("failed to run grim")?;
        if !out.status.success() {
            bail!("grim: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    }
}

/// Splits a binary PPM (as written by grim) into size and RGB24 pixels.
pub fn parse_ppm(data: &[u8]) -> Result<(u32, u32, &[u8])> {
    let mut pos = 0;
    let mut fields = [&data[..0]; 4];
    for field in &mut fields {
        while data.get(pos).is_some_and(u8::is_ascii_whitespace) {
            pos += 1;
        }
        let start = pos;
        while data.get(pos).is_some_and(|b| !b.is_ascii_whitespace()) {
            pos += 1;
        }
        *field = &data[start..pos];
    }
    let number = |f: &[u8]| -> Result<u32> {
        std::str::from_utf8(f)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow!("bad PPM header"))
    };
    if fields[0] != b"P6" || number(fields[3])? != 255 {
        bail!("not an 8-bit P6 PPM");
    }
    let (w, h) = (number(fields[1])?, number(fields[2])?);
    let len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(3))
        .context("PPM too large")?;
    // Exactly one whitespace byte separates the header from the pixels.
    let pixels = data.get(pos + 1..).context("truncated PPM")?;
    if pixels.len() != len {
        bail!("PPM size mismatch: {} != {len}", pixels.len());
    }
    Ok((w, h, pixels))
}

pub fn ffmpeg_args(encoder: H264Encoder, width: u32, height: u32, fps: u32) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| (*s).to_owned()));
    push(&["-hide_banner", "-loglevel", "error", "-nostdin"]);
    push(&["-probesize", "32", "-analyzeduration", "0"]);
    push(&["-use_wallclock_as_timestamps", "1"]);
    push(&["-f", "rawvideo", "-pix_fmt", "rgb24", "-video_size"]);
    push(&[&format!("{width}x{height}")]);
    push(&["-framerate", &fps.to_string(), "-i", "pipe:0"]);
    // 4:2:0 needs even dimensions.
    push(&["-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p"]);
    push(&["-fps_mode", "passthrough", "-c:v", encoder.name()]);
    push(encoder.codec_args());
    push(&["-bf", "0", "-g", &(fps * 4).to_string()]);
    push(&["-maxrate", "30M", "-bufsize", "4M"]);
    push(&[
        "-movflags",
        "frag_every_frame+empty_moov+default_base_moof",
        "-flush_packets",
        "1",
        "-f",
        "mp4",
        "pipe:1",
    ]);
    a
}

/// A running ffmpeg encoder.
pub struct Ffmpeg {
    /// Killed on drop.
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

pub fn spawn_ffmpeg(encoder: H264Encoder, width: u32, height: u32, fps: u32) -> Result<Ffmpeg> {
    let mut child = Command::new("ffmpeg")
        .args(ffmpeg_args(encoder, width, height, fps))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("failed to start ffmpeg")?;
    let stdin = child.stdin.take().context("no ffmpeg stdin")?;
    let stdout = child.stdout.take().context("no ffmpeg stdout")?;
    Ok(Ffmpeg {
        child,
        stdin,
        stdout,
    })
}

/// A piece of a fragmented MP4 stream.
#[derive(Debug, PartialEq, Eq)]
pub enum Segment {
    /// `ftyp` + `moov`.
    Init(Vec<u8>),
    /// `moof` + `mdat`.
    Media(Vec<u8>),
}

/// Reads an fMP4 byte stream and groups its boxes into segments.
pub struct SegmentReader<R> {
    reader: R,
}

impl<R: AsyncRead + Unpin> SegmentReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    async fn read_box(&mut self) -> Result<Option<([u8; 4], Vec<u8>)>> {
        let mut header = [0u8; 8];
        match self.reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = [header[4], header[5], header[6], header[7]];
        if !(8..=MAX_BOX).contains(&size) {
            bail!("invalid MP4 box size {size}");
        }
        let mut data = header.to_vec();
        data.resize(size, 0);
        self.reader.read_exact(&mut data[8..]).await?;
        Ok(Some((kind, data)))
    }

    /// Returns the next segment, or `None` at end of stream. Not cancel-safe.
    pub async fn next_segment(&mut self) -> Result<Option<Segment>> {
        let mut buf = Vec::new();
        while let Some((kind, data)) = self.read_box().await? {
            match &kind {
                b"ftyp" | b"moof" => buf = data,
                b"moov" => {
                    buf.extend(data);
                    return Ok(Some(Segment::Init(buf)));
                }
                b"mdat" => {
                    buf.extend(data);
                    return Ok(Some(Segment::Media(buf)));
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = "Encoders:
 V..... = Video
 A..... = Audio
 ------
 V....D av1_nvenc            NVIDIA NVENC av1 encoder (codec av1)
 V....D libx264              libx264 H.264 (codec h264)
 V....D libx264rgb           libx264 RGB (codec h264)
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)
 A....D aac                  AAC
";

    #[test]
    fn parses_encoder_listing() {
        assert_eq!(
            parse_encoders(LISTING),
            ["av1_nvenc", "h264_nvenc", "libx264"]
        );
        assert!(parse_encoders("garbage h264_nvenc").is_empty());
    }

    #[test]
    fn prefers_nvenc_then_x264() {
        let mut p = Probe {
            working: vec!["libx264", "h264_nvenc"],
            ..Default::default()
        };
        assert_eq!(p.h264(), Some(H264Encoder::Nvenc));
        p.working = vec!["libx264"];
        assert_eq!(p.h264(), Some(H264Encoder::X264));
        p.working = vec!["av1_nvenc"];
        assert_eq!(p.h264(), None);
    }

    #[test]
    fn parses_ppm() {
        let mut data = b"P6\n2 1\n255\n".to_vec();
        data.extend([10, 20, 30, 40, 50, 60]);
        let (w, h, px) = parse_ppm(&data).unwrap();
        assert_eq!((w, h, px.len()), (2, 1, 6));
        // A first pixel that looks like whitespace must survive.
        let mut ws = b"P6\n1 1\n255\n".to_vec();
        ws.extend([b' ', b'\n', 0]);
        assert_eq!(parse_ppm(&ws).unwrap().2, [b' ', b'\n', 0]);
        assert!(parse_ppm(b"P6\n2 1\n255\n\0").is_err());
        assert!(parse_ppm(b"").is_err());
    }

    #[test]
    fn grim_quality_only_for_jpeg() {
        let c = CaptureConfig {
            output: "ghost-1".into(),
            grim_scale: 1.5,
            quality: 70,
        };
        assert_eq!(
            c.grim_args("jpeg").join(" "),
            "-c -o ghost-1 -t jpeg -s 1.5000 -q 70 -"
        );
        assert!(!c.grim_args("ppm").contains(&"-q".to_owned()));
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = (body.len() as u32 + 8).to_be_bytes().to_vec();
        b.extend(kind);
        b.extend(body);
        b
    }

    #[tokio::test]
    async fn splits_fragmented_mp4() {
        let init = [mp4_box(b"ftyp", b"a"), mp4_box(b"moov", b"bb")].concat();
        let media = [mp4_box(b"moof", b"c"), mp4_box(b"mdat", b"dd")].concat();
        let stream = [init.clone(), media.clone(), mp4_box(b"mfra", b"")].concat();
        let mut r = SegmentReader::new(stream.as_slice());
        assert_eq!(r.next_segment().await.unwrap(), Some(Segment::Init(init)));
        assert_eq!(r.next_segment().await.unwrap(), Some(Segment::Media(media)));
        assert_eq!(r.next_segment().await.unwrap(), None);

        let bad = [0, 0, 0, 1, b'm', b'd', b'a', b't'];
        assert!(
            SegmentReader::new(bad.as_slice())
                .next_segment()
                .await
                .is_err()
        );
    }

    /// Exercises the real ffmpeg muxer with synthetic frames.
    #[tokio::test]
    async fn ffmpeg_emits_init_then_one_segment_per_frame() {
        use tokio::io::AsyncWriteExt;
        if !on_path("ffmpeg") || !encoder_works("libx264").await {
            return;
        }
        let Ffmpeg {
            mut child,
            mut stdin,
            stdout,
        } = spawn_ffmpeg(H264Encoder::X264, 320, 240, 30).unwrap();
        let writer = tokio::spawn(async move {
            for i in 0..5u8 {
                stdin.write_all(&vec![i * 40; 320 * 240 * 3]).await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let mut reader = SegmentReader::new(stdout);
        let mut inits = 0;
        let mut media = 0;
        while let Some(s) = reader.next_segment().await.unwrap() {
            match s {
                Segment::Init(d) => {
                    assert!(d.windows(4).any(|w| w == b"avcC"));
                    inits += 1;
                }
                Segment::Media(_) => media += 1,
            }
        }
        writer.await.unwrap();
        assert!(child.wait().await.unwrap().success());
        assert_eq!((inits, media), (1, 5));
    }
}
