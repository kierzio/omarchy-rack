//! Authenticated, encrypted clipboard and notification mesh.
//!
//! Frame: `"ABM1" || nonce (24 bytes) || XChaCha20-Poly1305(JSON envelope)`,
//! with the magic as associated data. TCP prefixes each frame with its length
//! as a big-endian u32; UDP carries one frame per datagram.

use crate::{mdns, net, pairing, proc};
use anyhow::{anyhow, bail, Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{RwLock, Semaphore};
use tokio::task::JoinSet;

const MAGIC: &[u8; 4] = b"ABM1";
const NONCE: usize = 24;
pub const MAX_CLIPBOARD: usize = 1024 * 1024;
/// Room for JSON escaping of a full clipboard.
pub const MAX_FRAME: usize = 7 * MAX_CLIPBOARD;
const MAX_SKEW_MS: u64 = 120_000;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Message {
    ClipSync { text: String },
    Notification { title: String, body: String },
    Ping,
    Pong,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: String,
    pub sent_ms: u64,
    pub node: String,
    pub name: String,
    pub message: Message,
}

pub struct Cipher(XChaCha20Poly1305);

impl Cipher {
    pub fn new(key: &pairing::Key) -> Self {
        let subkey = key.derive("airbeam 2026 mesh v1 encryption");
        Self(XChaCha20Poly1305::new(&subkey.into()))
    }

    pub fn seal(&self, envelope: &Envelope) -> Result<Vec<u8>> {
        let mut nonce = [0u8; NONCE];
        getrandom::fill(&mut nonce).context("reading OS randomness")?;
        let plain = serde_json::to_vec(envelope)?;
        let sealed = self
            .0
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: &plain, aad: MAGIC })
            .map_err(|_| anyhow!("encryption failed"))?;
        Ok([MAGIC.as_slice(), &nonce, &sealed].concat())
    }

    pub fn open(&self, frame: &[u8]) -> Result<Envelope> {
        if frame.len() < MAGIC.len() + NONCE + 16 || &frame[..4] != MAGIC {
            bail!("not an airbeam mesh frame");
        }
        let (nonce, sealed) = frame[4..].split_at(NONCE);
        let plain = self
            .0
            .decrypt(XNonce::from_slice(nonce), Payload { msg: sealed, aad: MAGIC })
            .map_err(|_| anyhow!("authentication failed (different pairing token?)"))?;
        serde_json::from_slice(&plain).context("malformed envelope")
    }
}

/// Rejects stale and repeated messages.
#[derive(Default)]
pub struct ReplayGuard {
    seen: HashMap<String, u64>,
}

impl ReplayGuard {
    pub fn accept(&mut self, envelope: &Envelope, now_ms: u64) -> bool {
        if now_ms.abs_diff(envelope.sent_ms) > MAX_SKEW_MS {
            return false;
        }
        self.seen.retain(|_, sent| now_ms.saturating_sub(*sent) <= MAX_SKEW_MS);
        self.seen.insert(envelope.id.clone(), envelope.sent_ms).is_none()
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).context("reading OS randomness")?;
    Ok(pairing::hex(&bytes))
}

#[derive(Clone)]
pub enum Clipboard {
    System,
    Memory(Arc<Mutex<String>>),
    Disabled,
}

#[cfg(target_os = "macos")]
const PASTE: (&str, &[&str]) = ("pbpaste", &[]);
#[cfg(target_os = "macos")]
const COPY: (&str, &[&str]) = ("pbcopy", &[]);
#[cfg(not(target_os = "macos"))]
const PASTE: (&str, &[&str]) = ("wl-paste", &["--no-newline", "--type", "text"]);
#[cfg(not(target_os = "macos"))]
const COPY: (&str, &[&str]) = ("wl-copy", &["--type", "text/plain"]);

impl Clipboard {
    /// Current text, or `None` if empty, non-text, too large or marked secret.
    pub async fn read(&self) -> Option<String> {
        let text = match self {
            Self::Disabled => return None,
            Self::Memory(cell) => cell.lock().ok()?.clone(),
            Self::System => {
                // Password managers mark secrets; leave those on this machine.
                #[cfg(not(target_os = "macos"))]
                {
                    let types = run_output("wl-paste", &["--list-types"]).await?;
                    if types.contains("x-kde-passwordManagerHint") {
                        return None;
                    }
                }
                run_output(PASTE.0, PASTE.1).await?
            }
        };
        (!text.is_empty() && text.len() <= MAX_CLIPBOARD).then_some(text)
    }

    pub async fn write(&self, text: &str) -> Result<()> {
        match self {
            Self::Disabled => Ok(()),
            Self::Memory(cell) => {
                *cell.lock().map_err(|_| anyhow!("poisoned"))? = text.to_string();
                Ok(())
            }
            Self::System => {
                let mut child = tokio::process::Command::new(COPY.0)
                    .args(COPY.1)
                    .stdin(std::process::Stdio::piped())
                    // wl-copy forks a server that would keep pipes open.
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .with_context(|| format!("starting {}", COPY.0))?;
                let mut stdin = child.stdin.take().context("no stdin")?;
                stdin.write_all(text.as_bytes()).await?;
                drop(stdin);
                let status = tokio::time::timeout(IO_TIMEOUT, child.wait()).await??;
                anyhow::ensure!(status.success(), "{} failed", COPY.0);
                Ok(())
            }
        }
    }
}

async fn run_output(program: &str, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).stderr(std::process::Stdio::null()).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(3), command.output()).await.ok()?.ok()?;
    output.status.success().then(|| String::from_utf8(output.stdout).ok()).flatten()
}

pub struct Node {
    pub id: String,
    name: String,
    cipher: Cipher,
    clipboard: Clipboard,
    /// Hash of the last clipboard text seen; held across reads and writes to stop echoes.
    last: tokio::sync::Mutex<Option<blake3::Hash>>,
    replay: Mutex<ReplayGuard>,
}

impl Node {
    pub fn new(key: &pairing::Key, name: String, clipboard: Clipboard) -> Result<Self> {
        Ok(Self {
            id: random_id()?,
            name,
            cipher: Cipher::new(key),
            clipboard,
            last: Default::default(),
            replay: Default::default(),
        })
    }

    fn envelope(&self, message: Message) -> Result<Envelope> {
        Ok(Envelope {
            id: random_id()?,
            sent_ms: now_ms(),
            node: self.id.clone(),
            name: self.name.clone(),
            message,
        })
    }

    pub fn seal(&self, message: Message) -> Result<Vec<u8>> {
        self.cipher.seal(&self.envelope(message)?)
    }

    /// Authenticates a frame and checks that it is fresh and not our own.
    fn accept(&self, frame: &[u8]) -> Result<Envelope> {
        let envelope = self.cipher.open(frame)?;
        if envelope.node == self.id {
            bail!("own message");
        }
        let fresh = self.replay.lock().map_err(|_| anyhow!("poisoned"))?.accept(&envelope, now_ms());
        anyhow::ensure!(fresh, "stale or replayed message (are the clocks in sync?)");
        Ok(envelope)
    }

    /// Applies a message, returning a reply if one is due.
    async fn handle(&self, envelope: Envelope) -> Result<Option<Vec<u8>>> {
        match envelope.message {
            Message::ClipSync { text } => {
                anyhow::ensure!(text.len() <= MAX_CLIPBOARD, "clipboard too large");
                let mut last = self.last.lock().await;
                let hash = blake3::hash(text.as_bytes());
                if *last != Some(hash) && !matches!(self.clipboard, Clipboard::Disabled) {
                    self.clipboard.write(&text).await?;
                    *last = Some(hash);
                    println!("mesh: clipboard updated from {:?}", envelope.name);
                }
                Ok(None)
            }
            Message::Notification { title, body } => {
                println!("mesh: notification from {:?}: {title:?}", envelope.name);
                proc::notify(&title, &body);
                Ok(None)
            }
            Message::Ping => Ok(Some(self.seal(Message::Pong)?)),
            Message::Pong => Ok(None),
        }
    }

    /// The clipboard text if it changed since it was last seen.
    pub async fn poll_clipboard(&self) -> Option<String> {
        let mut last = self.last.lock().await;
        let text = self.clipboard.read().await?;
        let hash = blake3::hash(text.as_bytes());
        (last.replace(hash) != Some(hash)).then_some(text)
    }
}

async fn write_frame(io: &mut (impl AsyncWrite + Unpin), frame: &[u8]) -> Result<()> {
    io.write_u32(u32::try_from(frame.len())?).await?;
    io.write_all(frame).await?;
    io.flush().await?;
    Ok(())
}

async fn read_frame(io: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let length = io.read_u32().await? as usize;
    anyhow::ensure!(length <= MAX_FRAME, "oversized frame");
    // Grow as bytes arrive so a bare length prefix costs nothing.
    let mut frame = Vec::new();
    io.take(length as u64).read_to_end(&mut frame).await?;
    anyhow::ensure!(frame.len() == length, "truncated frame");
    Ok(frame)
}

/// Sends one frame over TCP.
pub async fn send_tcp(target: SocketAddr, frame: &[u8]) -> Result<()> {
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut stream = TcpStream::connect(target).await?;
        write_frame(&mut stream, frame).await?;
        stream.shutdown().await?;
        // The peer closes once it has handled the message.
        let _ = stream.read(&mut [0u8; 1]).await;
        Ok(())
    })
    .await
    .context("timed out")?
}

/// Pings a peer over UDP and returns its name and the round-trip time.
pub async fn ping(node: &Node, target: SocketAddr) -> Result<(String, Duration)> {
    let bind: SocketAddr = if target.is_ipv4() { "0.0.0.0:0".parse()? } else { "[::]:0".parse()? };
    let socket = UdpSocket::bind(bind).await?;
    socket.connect(target).await?;
    let started = std::time::Instant::now();
    socket.send(&node.seal(Message::Ping)?).await?;
    let mut buffer = [0u8; 2048];
    let n = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buffer))
        .await
        .context("no reply")??;
    let reply = node.accept(&buffer[..n])?;
    anyhow::ensure!(reply.message == Message::Pong, "unexpected reply");
    Ok((reply.name, started.elapsed()))
}

async fn serve_tcp(node: Arc<Node>, mut stream: TcpStream) -> Result<()> {
    let frame = tokio::time::timeout(IO_TIMEOUT, read_frame(&mut stream)).await??;
    let envelope = node.accept(&frame)?;
    if let Some(reply) = node.handle(envelope).await? {
        write_frame(&mut stream, &reply).await?;
    }
    Ok(())
}

/// Accepts messages until the future is dropped.
pub async fn serve(node: Arc<Node>, tcp: TcpListener, udp: UdpSocket) -> Result<()> {
    let slots = Arc::new(Semaphore::new(16));
    let mut connections = JoinSet::new();
    let mut datagram = vec![0u8; 65536];
    loop {
        tokio::select! {
            accepted = tcp.accept() => {
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        eprintln!("mesh: accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let node = node.clone();
                connections.spawn(async move {
                    let _slot = slot;
                    if let Err(e) = serve_tcp(node, stream).await {
                        eprintln!("mesh: dropped message from {peer}: {e:#}");
                    }
                });
            }
            received = udp.recv_from(&mut datagram) => {
                let Ok((n, peer)) = received else { continue };
                // UDP is for small control messages; unauthenticated noise is ignored silently.
                let Ok(envelope) = node.accept(&datagram[..n]) else { continue };
                if envelope.message == Message::Ping {
                    if let Ok(Some(reply)) = node.handle(envelope).await {
                        let _ = udp.send_to(&reply, peer).await;
                    }
                }
            }
            Some(_) = connections.join_next() => {}
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub port: u16,
    pub name: String,
    pub peers: Vec<SocketAddr>,
    pub clipboard: bool,
    pub mdns: bool,
    /// Send this to every peer and exit instead of serving.
    pub one_shot: Option<Message>,
}

/// Peers advertising the same key, excluding this process.
async fn discover(node_id: &str, fingerprint: &str) -> Result<Vec<mdns::Peer>> {
    Ok(mdns::browse()
        .await?
        .into_iter()
        .filter(|p| p.txt_value("kf") == Some(fingerprint) && p.txt_value("node") != Some(node_id))
        .collect())
}

async fn send_once(node: &Node, options: &Options, fingerprint: &str, message: Message) -> Result<()> {
    let mut targets: BTreeSet<SocketAddr> = options.peers.iter().copied().collect();
    if options.mdns {
        let own_host = format!("{}.local", net::hostname());
        let found = discover(&node.id, fingerprint).await?;
        targets.extend(found.iter().filter(|p| p.host != own_host).map(|p| p.addr));
    }
    anyhow::ensure!(!targets.is_empty(), "mesh: no peers found (try --peer ip:port)");
    let mut delivered = 0;
    for target in targets {
        let result = if message == Message::Ping {
            ping(node, target).await.map(|(name, rtt)| format!("pong from {name:?} in {rtt:.1?}"))
        } else {
            send_tcp(target, &node.seal(message.clone())?).await.map(|()| "sent".into())
        };
        match result {
            Ok(done) => {
                delivered += 1;
                println!("mesh: {target}: {done}");
            }
            Err(e) => eprintln!("mesh: {target}: {e:#}"),
        }
    }
    anyhow::ensure!(delivered > 0, "mesh: no peer could be reached");
    Ok(())
}

pub async fn run(options: Options) -> Result<()> {
    let key = pairing::load_or_create()?;
    let fingerprint = key.fingerprint();
    let clipboard = if !options.clipboard || options.one_shot.is_some() {
        Clipboard::Disabled
    } else if proc::has_tool(COPY.0) && proc::has_tool(PASTE.0) {
        Clipboard::System
    } else {
        eprintln!("mesh: {} / {} not found; clipboard sync is off", COPY.0, PASTE.0);
        Clipboard::Disabled
    };
    let node = Arc::new(Node::new(&key, options.name.clone(), clipboard)?);
    if let Some(message) = options.one_shot.clone() {
        return send_once(&node, &options, &fingerprint, message).await;
    }

    let tcp = net::listen_all(options.port)
        .await
        .with_context(|| format!("mesh: cannot listen on TCP port {}", options.port))?;
    let udp = UdpSocket::bind(tcp.local_addr()?)
        .await
        .with_context(|| format!("mesh: cannot listen on UDP port {}", options.port))?;
    let _record = if options.mdns {
        let txt = [format!("node={}", node.id), format!("kf={fingerprint}"), "v=1".into()];
        // Instance names must be unique on the LAN, so include the host.
        let instance = format!("{} on {}", options.name, net::hostname());
        Some(mdns::Registration::publish(&instance, mdns::AIRBEAM, options.port, &txt)?)
    } else {
        None
    };
    println!("mesh: listening on port {} (key {fingerprint})", options.port);

    let peers = Arc::new(RwLock::new(options.peers.clone()));
    let browse = async {
        if !options.mdns {
            return std::future::pending::<()>().await;
        }
        loop {
            match discover(&node.id, &fingerprint).await {
                Ok(found) => {
                    let mut all: BTreeSet<SocketAddr> = options.peers.iter().copied().collect();
                    all.extend(found.iter().map(|p| p.addr));
                    let all: Vec<SocketAddr> = all.into_iter().collect();
                    let mut current = peers.write().await;
                    if *current != all {
                        println!("mesh: peers {all:?}");
                        *current = all;
                    }
                }
                Err(e) => eprintln!("mesh: discovery: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    };

    let watch = async {
        // Whatever is already on the clipboard stays local until it changes.
        node.poll_clipboard().await;
        let mut sends = JoinSet::new();
        loop {
            tokio::time::sleep(Duration::from_millis(750)).await;
            while sends.try_join_next().is_some() {}
            let Some(text) = node.poll_clipboard().await else { continue };
            for target in peers.read().await.iter().copied() {
                let Ok(frame) = node.seal(Message::ClipSync { text: text.clone() }) else { continue };
                sends.spawn(async move {
                    if let Err(e) = send_tcp(target, &frame).await {
                        eprintln!("mesh: {target}: {e:#}");
                    }
                });
            }
        }
    };

    tokio::select! {
        result = serve(node.clone(), tcp, udp) => result,
        () = browse => Ok(()),
        () = watch => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> pairing::Key {
        pairing::Key::from_bytes([byte; 32])
    }

    fn envelope(message: Message) -> Envelope {
        Envelope { id: random_id().unwrap(), sent_ms: now_ms(), node: "a".into(), name: "A".into(), message }
    }

    #[test]
    fn seals_and_opens_every_message() {
        let cipher = Cipher::new(&key(1));
        for message in [
            Message::ClipSync { text: "héllo\n\0".into() },
            Message::Notification { title: "t".into(), body: "b".into() },
            Message::Ping,
            Message::Pong,
        ] {
            let e = envelope(message);
            let sealed = cipher.seal(&e).unwrap();
            assert_eq!(cipher.open(&sealed).unwrap(), e);
            assert_ne!(cipher.seal(&e).unwrap(), sealed, "nonce must be fresh");
        }
    }

    #[test]
    fn rejects_tampering_truncation_and_wrong_key() {
        let cipher = Cipher::new(&key(1));
        let sealed = cipher.seal(&envelope(Message::ClipSync { text: "secret".into() })).unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 1;
            assert!(cipher.open(&bad).is_err(), "byte {i}");
            assert!(cipher.open(&sealed[..i]).is_err(), "length {i}");
        }
        assert!(Cipher::new(&key(2)).open(&sealed).is_err());
    }

    #[test]
    fn replay_and_skew() {
        let mut guard = ReplayGuard::default();
        let e = envelope(Message::Ping);
        assert!(guard.accept(&e, e.sent_ms));
        assert!(!guard.accept(&e, e.sent_ms));
        assert!(!guard.accept(&envelope(Message::Ping), e.sent_ms + MAX_SKEW_MS + 1000));
    }

    async fn start(byte: u8, clipboard: Clipboard) -> (Arc<Node>, SocketAddr, tokio::task::JoinHandle<Result<()>>) {
        let node = Arc::new(Node::new(&key(byte), "peer".into(), clipboard).unwrap());
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = tcp.local_addr().unwrap();
        let udp = UdpSocket::bind(address).await.unwrap();
        let task = tokio::spawn(serve(node.clone(), tcp, udp));
        (node, address, task)
    }

    #[tokio::test]
    async fn clipboard_and_ping_over_loopback_without_echo() {
        let cell = Arc::new(Mutex::new(String::from("old")));
        let (server, address, task) = start(3, Clipboard::Memory(cell.clone())).await;
        assert_eq!(server.poll_clipboard().await.as_deref(), Some("old"));

        let sender = Node::new(&key(3), "sender".into(), Clipboard::Disabled).unwrap();
        let frame = sender.seal(Message::ClipSync { text: "new".into() }).unwrap();
        send_tcp(address, &frame).await.unwrap();
        assert_eq!(*cell.lock().unwrap(), "new");
        assert_eq!(server.poll_clipboard().await, None, "received text is not sent back");

        *cell.lock().unwrap() = "local".into();
        send_tcp(address, &frame).await.unwrap();
        assert_eq!(*cell.lock().unwrap(), "local", "replayed frame ignored");

        assert_eq!(ping(&sender, address).await.unwrap().0, "peer");
        let stranger = Node::new(&key(4), "x".into(), Clipboard::Disabled).unwrap();
        send_tcp(address, &stranger.seal(Message::ClipSync { text: "evil".into() }).unwrap()).await.unwrap();
        assert_eq!(*cell.lock().unwrap(), "local");
        task.abort();
    }
}
