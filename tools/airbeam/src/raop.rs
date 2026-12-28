//! RAOP (AirPlay 1 audio) receiver.

pub mod audio;
pub mod crypto;
pub mod metadata;
pub mod rtp;
pub mod rtsp;
pub mod sdp;
pub mod session;

use crate::{mdns, net, pairing, proc};
use anyhow::{bail, Context, Result};
use audio::{Decoder, Sink, SinkKind, Volume};
use metadata::Track;
use rsa::RsaPrivateKey;
use sdp::StreamConfig;
use session::{Backend, Cipher, ClientPorts, Identity, ServerPorts, Session, SetupError};
use std::net::{IpAddr, SocketAddr, UdpSocket as StdUdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;

/// Fixed UDP range so a firewall rule can name it.
pub const UDP_PORTS: std::ops::RangeInclusive<u16> = 6001..=6030;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct Options {
    pub name: String,
    pub port: u16,
    pub rsa_key: Option<PathBuf>,
    /// Advertised `et` TXT value.
    pub et: String,
    pub output: Option<PathBuf>,
    pub mdns: bool,
}

struct Shared {
    mac: [u8; 6],
    key: Option<Arc<RsaPrivateKey>>,
    sink: SinkKind,
    busy: Arc<AtomicBool>,
}

fn load_rsa_key(explicit: Option<&PathBuf>) -> Result<Option<Arc<RsaPrivateKey>>> {
    let path = match explicit {
        Some(path) => path.clone(),
        None => {
            let default = pairing::config_dir()?.join("airport.pem");
            if !default.exists() {
                return Ok(None);
            }
            default
        }
    };
    let pem = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Some(Arc::new(crypto::load_key(&pem)?)))
}

pub async fn run(options: Options) -> Result<()> {
    if options.et.is_empty() || !options.et.bytes().all(|b| b.is_ascii_digit() || b == b',') {
        bail!("--et takes a comma-separated list of numbers, such as 0,1");
    }
    // The instance label is `<12 hex>@<name>` and DNS labels stop at 63 bytes.
    if options.name.is_empty() || options.name.len() > 50 {
        bail!("--name must be 1 to 50 bytes");
    }
    let shared = Arc::new(Shared {
        mac: net::device_id(&options.name),
        key: load_rsa_key(options.rsa_key.as_ref())?,
        sink: options.output.clone().map_or(SinkKind::PipeWire, SinkKind::File),
        busy: Arc::default(),
    });
    let listener = net::listen_all(options.port)
        .await
        .with_context(|| format!("airplay: cannot listen on port {}", options.port))?;

    let _records = if options.mdns {
        Some((
            mdns::Registration::publish(
                &mdns::raop_instance(shared.mac, &options.name),
                mdns::RAOP,
                options.port,
                &mdns::raop_txt(&options.et),
            )?,
            mdns::Registration::publish(&options.name, mdns::AIRPLAY, options.port, &mdns::airplay_txt(shared.mac))?,
        ))
    } else {
        None
    };
    println!("airplay: \"{}\" listening on port {}", options.name, options.port);
    if shared.key.is_none() && options.et.split(',').any(|e| e == "1") {
        println!(
            "airplay: no RSA key loaded. Senders that require Apple authentication or encryption \
             will fail; see the README."
        );
    }

    let slots = Arc::new(Semaphore::new(16));
    // Dropping the set aborts every connection, which tears down its players.
    let mut connections = JoinSet::new();
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    eprintln!("airplay: accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
            Some(_) = connections.join_next() => continue,
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let shared = shared.clone();
        connections.spawn(async move {
            let _slot = slot;
            if let Err(e) = serve(stream, peer, shared).await {
                eprintln!("airplay: {peer}: {e:#}");
            }
        });
    }
}

async fn serve(mut stream: TcpStream, peer: SocketAddr, shared: Arc<Shared>) -> Result<()> {
    // Without this a sender that drops off Wi-Fi would hold the playback slot forever.
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10))
        .with_retries(3);
    socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive)?;
    let local_ip = stream.local_addr()?.ip();
    let backend = Live {
        peer: peer.ip(),
        local: stream.local_addr()?,
        sink: shared.sink.clone(),
        busy: shared.busy.clone(),
        volume: Volume::default(),
        stream: None,
        last_title: None,
    };
    let identity = Identity { mac: shared.mac, local_ip, key: shared.key.clone() };
    let mut session = Session::new(identity, backend);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        while let Some((request, used)) = rtsp::parse_request(&buffer)? {
            buffer.drain(..used);
            let response = session.handle(&request);
            stream.write_all(&response.encode()).await?;
            if response.header("Connection") == Some("close") {
                return Ok(());
            }
        }
        // A playing sender may be silent on TCP for hours; an idle one may not.
        let read = stream.read(&mut chunk);
        let n = if matches!(session.state, session::State::Ready | session::State::Recording) {
            read.await?
        } else {
            match tokio::time::timeout(IDLE_TIMEOUT, read).await {
                Ok(n) => n?,
                Err(_) => return Ok(()),
            }
        };
        if n == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

/// Marks the single playback slot as taken until dropped.
struct Slot(Arc<AtomicBool>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

struct Playing {
    control: mpsc::UnboundedSender<Option<u16>>,
    task: tokio::task::JoinHandle<()>,
    _slot: Slot,
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Connects the state machine to sockets and PipeWire.
struct Live {
    peer: IpAddr,
    local: SocketAddr,
    sink: SinkKind,
    busy: Arc<AtomicBool>,
    volume: Volume,
    stream: Option<Playing>,
    last_title: Option<String>,
}

fn bind_udp(local: SocketAddr) -> std::io::Result<StdUdpSocket> {
    let mut address = local;
    for port in UDP_PORTS {
        address.set_port(port);
        if let Ok(socket) = StdUdpSocket::bind(address) {
            return Ok(socket);
        }
    }
    address.set_port(0);
    StdUdpSocket::bind(address)
}

impl Live {
    fn start(
        &mut self,
        stream: &StreamConfig,
        cipher: Option<Cipher>,
        client: ClientPorts,
        slot: Slot,
    ) -> Result<ServerPorts> {
        let mut sockets = Vec::with_capacity(3);
        for _ in 0..3 {
            let socket = bind_udp(self.local)?;
            socket.set_nonblocking(true)?;
            sockets.push(UdpSocket::from_std(socket)?);
        }
        let port = |i: usize| sockets[i].local_addr().map(|a| a.port());
        let ports = ServerPorts { audio: port(0)?, control: port(1)?, timing: port(2)? };
        let receiver = Receiver {
            peer: self.peer.to_canonical(),
            control_target: client.control.map(|p| {
                let mut target = self.local;
                target.set_ip(self.peer);
                target.set_port(p);
                target
            }),
            payload_type: stream.payload_type,
            sample_rate: stream.sample_rate,
            decoder: Decoder::new(stream, cipher)?,
            sink_kind: self.sink.clone(),
            sink: Sink::open(&self.sink, stream.sample_rate)?,
            volume: self.volume.clone(),
            reorder: rtp::Reorder::default(),
            errors: 0,
            started: false,
        };
        let (control, commands) = mpsc::unbounded_channel();
        let task = tokio::spawn(receiver.run(sockets, commands));
        self.stream = Some(Playing { control, task, _slot: slot });
        Ok(ports)
    }
}

impl Backend for Live {
    fn setup(
        &mut self,
        stream: &StreamConfig,
        cipher: Option<Cipher>,
        client: ClientPorts,
    ) -> Result<ServerPorts, SetupError> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(SetupError::Busy);
        }
        let slot = Slot(self.busy.clone());
        self.start(stream, cipher, client, slot).map_err(SetupError::Failed)
    }

    fn flush(&mut self, next_sequence: Option<u16>) {
        if let Some(playing) = &self.stream {
            let _ = playing.control.send(next_sequence);
        }
    }

    fn set_volume(&mut self, db: f32) {
        self.volume.set_db(db);
    }

    fn metadata(&mut self, track: Track) {
        let Some(title) = track.title else { return };
        if self.last_title.as_ref() == Some(&title) {
            return;
        }
        let by = [track.artist, track.album].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        // Debug formatting keeps remote control characters out of the terminal.
        println!("airplay: now playing {title:?} {by:?}");
        proc::notify(&title, &by);
        self.last_title = Some(title);
    }

    fn teardown(&mut self) {
        self.stream = None;
    }
}

struct Receiver {
    peer: IpAddr,
    control_target: Option<SocketAddr>,
    payload_type: u8,
    sample_rate: u32,
    decoder: Decoder,
    sink_kind: SinkKind,
    sink: Sink,
    volume: Volume,
    reorder: rtp::Reorder<Vec<u8>>,
    errors: u32,
    started: bool,
}

/// NTP timestamp as used by RAOP timing packets.
fn ntp_now() -> [u8; 8] {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = now.as_secs().wrapping_add(2_208_988_800) as u32;
    let fraction = ((u64::from(now.subsec_nanos()) << 32) / 1_000_000_000) as u32;
    ((u64::from(seconds) << 32) | u64::from(fraction)).to_be_bytes()
}

impl Receiver {
    async fn run(mut self, sockets: Vec<UdpSocket>, mut commands: mpsc::UnboundedReceiver<Option<u16>>) {
        let [audio, control, timing] = &sockets[..] else { return };
        let mut a = vec![0u8; 65536];
        let mut c = vec![0u8; 65536];
        let mut t = [0u8; 128];
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(Some(next)) => self.reorder.expect(next),
                    Some(None) => self.reorder.reset(),
                    None => return,
                },
                Ok((n, from)) = audio.recv_from(&mut a) => {
                    if from.ip().to_canonical() == self.peer {
                        self.audio_packet(&a[..n], control).await;
                    }
                }
                Ok((n, from)) = control.recv_from(&mut c) => {
                    // Type 0x56 wraps a retransmitted audio packet; sync packets need no action.
                    if from.ip().to_canonical() == self.peer && n > 16 && c[1] & 0x7f == 0x56 {
                        self.audio_packet(&c[4..n], control).await;
                    }
                }
                Ok((n, from)) = timing.recv_from(&mut t) => {
                    if from.ip().to_canonical() == self.peer && n >= 32 && t[1] & 0x7f == 0x52 {
                        let mut reply = [0u8; 32];
                        reply[..4].copy_from_slice(&[0x80, 0xd3, 0, 7]);
                        reply[8..16].copy_from_slice(&t[24..32]);
                        reply[16..24].copy_from_slice(&ntp_now());
                        reply[24..32].copy_from_slice(&ntp_now());
                        let _ = timing.send_to(&reply, from).await;
                    }
                }
            }
        }
    }

    async fn audio_packet(&mut self, data: &[u8], control: &UdpSocket) {
        let Ok((header, payload)) = rtp::parse_rtp(data) else { return };
        if header.payload_type != self.payload_type {
            return;
        }
        let pushed = self.reorder.push(header.sequence, payload.to_vec());
        if let (Some((first, count)), Some(target)) = (pushed.missing, self.control_target) {
            let mut request = [0x80, 0xd5, 0, 1, 0, 0, 0, 0];
            request[4..6].copy_from_slice(&first.to_be_bytes());
            request[6..8].copy_from_slice(&count.min(rtp::WINDOW as u16).to_be_bytes());
            let _ = control.send_to(&request, target).await;
        }
        for slot in pushed.ready {
            let mut samples = match slot {
                rtp::Slot::Lost => self.decoder.silence(),
                rtp::Slot::Packet(mut payload) => match self.decoder.decode(&mut payload) {
                    Ok(samples) => samples,
                    Err(e) => {
                        self.errors += 1;
                        if self.errors.is_power_of_two() {
                            eprintln!("airplay: {} undecodable packets, latest: {e:#}", self.errors);
                        }
                        self.decoder.silence()
                    }
                },
            };
            if !self.started {
                println!("airplay: receiving audio at {} Hz", self.sample_rate);
                self.started = true;
            }
            self.volume.apply(&mut samples);
            // A file sink is never reopened: that would truncate the capture.
            if !self.sink.play(&samples) && matches!(self.sink_kind, SinkKind::PipeWire) {
                match Sink::open(&self.sink_kind, self.sample_rate) {
                    Ok(sink) => self.sink = sink,
                    Err(e) => eprintln!("airplay: cannot restart playback: {e:#}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{block_padding::NoPadding, BlockEncryptMut, KeyIvInit};
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::{Oaep, RsaPublicKey};

    async fn rtsp(stream: &mut TcpStream, method: &str, headers: &str, body: &str) -> String {
        let request = format!(
            "{method} rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        let mut chunk = [0u8; 2048];
        while !reply.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "server closed during {method}");
            reply.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(reply).unwrap()
    }

    fn rtp_packet(sequence: u16, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, 0x60];
        p.extend(sequence.to_be_bytes());
        p.extend([0; 8]);
        p.extend_from_slice(payload);
        p
    }

    struct Server {
        port: u16,
        dir: PathBuf,
        task: tokio::task::JoinHandle<Result<()>>,
    }

    impl Server {
        async fn start(tag: &str, key_pem: Option<&str>) -> Self {
            let dir = std::env::temp_dir().join(format!("airbeam-raop-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let key_path = dir.join("key.pem");
            // An empty explicit key path would fail, so only pass one when given.
            let rsa_key = key_pem.map(|pem| {
                std::fs::write(&key_path, pem).unwrap();
                key_path.clone()
            });
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            let task = tokio::spawn(run(Options {
                name: "test".into(),
                port,
                rsa_key,
                et: "0".into(),
                output: Some(dir.join("out.pcm")),
                mdns: false,
            }));
            Self { port, dir, task }
        }

        async fn connect(&self) -> TcpStream {
            for _ in 0..100 {
                if let Ok(stream) = TcpStream::connect(("127.0.0.1", self.port)).await {
                    return stream;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("server did not start");
        }

        async fn expect_pcm(&self, expected: &[u8]) {
            let path = self.dir.join("out.pcm");
            for _ in 0..100 {
                if std::fs::read(&path).is_ok_and(|d| d.len() >= expected.len()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(std::fs::read(path).unwrap(), expected);
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    /// Announces, sets up and records; returns the server's audio port.
    async fn open_stream(stream: &mut TcpStream, sdp: &str) -> u16 {
        assert!(rtsp(stream, "ANNOUNCE", "Content-Type: application/sdp\r\n", sdp).await.contains(" 200 "));
        let transport = "Transport: RTP/AVP/UDP;unicast;mode=record;control_port=9;timing_port=9\r\n";
        let setup = rtsp(stream, "SETUP", transport, "").await;
        assert!(setup.contains(" 200 "), "{setup}");
        assert!(rtsp(stream, "RECORD", "", "").await.contains(" 200 "));
        let after = setup.split("server_port=").nth(1).unwrap();
        after.split(';').next().unwrap().parse().unwrap()
    }

    #[tokio::test]
    async fn l16_reordered_with_volume_and_single_sender() {
        let server = Server::start("l16", None).await;
        let mut client = server.connect().await;
        let sdp = "m=audio 0 RTP/AVP 96\r\na=rtpmap:96 L16/44100/2\r\n";
        let port = open_stream(&mut client, sdp).await;

        // A second sender is told the receiver is busy.
        let mut second = server.connect().await;
        rtsp(&mut second, "ANNOUNCE", "", sdp).await;
        let busy = rtsp(&mut second, "SETUP", "Transport: RTP/AVP/UDP;unicast\r\n", "").await;
        assert!(busy.contains(" 453 "), "{busy}");

        rtsp(&mut client, "SET_PARAMETER", "Content-Type: text/parameters\r\n", "volume: -20\r\n").await;
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for (seq, value) in [(1u16, 100i16), (3, 300), (2, 200)] {
            let payload = [value.to_be_bytes(), (-value).to_be_bytes()].concat();
            udp.send_to(&rtp_packet(seq, &payload), ("127.0.0.1", port)).await.unwrap();
        }
        let expected: Vec<u8> = [10i16, -10, 20, -20, 30, -30].iter().flat_map(|s| s.to_le_bytes()).collect();
        server.expect_pcm(&expected).await;

        // Once the first sender leaves, the slot is free again.
        rtsp(&mut client, "TEARDOWN", "", "").await;
        let free = rtsp(&mut second, "SETUP", "Transport: RTP/AVP/UDP;unicast\r\n", "").await;
        assert!(free.contains(" 200 "), "{free}");
    }

    #[tokio::test]
    async fn encrypted_alac_with_user_key() {
        let mut rng = rand::thread_rng();
        let private = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let pem = private.to_pkcs1_pem(Default::default()).unwrap();
        let server = Server::start("alac", Some(&pem)).await;
        let mut client = server.connect().await;

        let (key, iv) = ([5u8; 16], [6u8; 16]);
        let wrapped = RsaPublicKey::from(&private).encrypt(&mut rng, Oaep::new::<sha1::Sha1>(), &key).unwrap();
        let sdp = format!(
            "m=audio 0 RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n\
             a=rsaaeskey:{}\r\na=aesiv:{}\r\n",
            crypto::encode_base64(&wrapped),
            crypto::encode_base64(&iv)
        );
        let challenge = format!("Apple-Challenge: {}\r\n", crypto::encode_base64(&[1; 16]));
        assert!(rtsp(&mut client, "OPTIONS", &challenge, "").await.contains("Apple-Response: "));
        let port = open_stream(&mut client, &sdp).await;

        let samples: Vec<i16> = (0..40).map(|i| i * 700 - 14000).collect();
        let mut frame = audio::tests::verbatim_alac_frame(&samples);
        let whole = frame.len() / 16 * 16;
        cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into())
            .encrypt_padded_mut::<NoPadding>(&mut frame[..whole], whole)
            .unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        udp.send_to(&rtp_packet(7, &frame), ("127.0.0.1", port)).await.unwrap();
        server.expect_pcm(&rtp::to_le_bytes(&samples)).await;
    }
}
