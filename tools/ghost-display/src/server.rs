//! HTTP + WebSocket server.
//!
//! Binary messages (server → client) carry video:
//! `[kind u8][seq u32 LE][capture_ms u16 LE][payload]`.
//! Text messages are JSON: input events, `Ack` and `Ping` from the client;
//! `hello`, `pong` and `error` from the server.
//!
//! Flow control: the client acknowledges every video packet, and the server
//! keeps only a few in flight, so a slow link lowers the frame rate instead of
//! building up latency.

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::stream::FuturesOrdered;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::time::Instant;

use crate::encoder::{self, CaptureConfig, H264Encoder, Segment, SegmentReader};
use crate::input::{InputCommand, InputEvent};
use crate::qr::validate_token;

pub const PACKET_JPEG: u8 = 1;
pub const PACKET_H264_INIT: u8 = 2;
pub const PACKET_H264_MEDIA: u8 = 3;
pub const PACKET_HEADER: usize = 7;

const MAX_CLIENTS: usize = 4;
const JPEG_WINDOW: u64 = 3;
const H264_WINDOW: u64 = 4;
const IDLE_INTERVAL: Duration = Duration::from_millis(100);
/// Screenshots taken concurrently; one alone is too slow for 60 fps at HiDPI.
const CAPTURE_DEPTH: usize = 3;

const INDEX: &str = include_str!("../assets/index.html");
const ICON: &str = include_str!("../assets/icon.svg");
const MANIFEST: &str = include_str!("../assets/manifest.webmanifest");

pub type GrabFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + 'a>>;

/// Produces screenshots of the virtual display. `format` is `jpeg` or `ppm`.
pub trait FrameSource: Send + Sync + 'static {
    fn grab(&self, format: &'static str) -> GrabFuture<'_>;
}

impl FrameSource for CaptureConfig {
    fn grab(&self, format: &'static str) -> GrabFuture<'_> {
        Box::pin(CaptureConfig::grab(self, format))
    }
}

pub struct ServerConfig {
    /// `None` disables authentication.
    pub token: Option<String>,
    pub fps: u32,
    /// `None` disables the H.264 stream.
    pub h264: Option<H264Encoder>,
    pub source: Arc<dyn FrameSource>,
    pub input: mpsc::Sender<InputCommand>,
}

struct Frame {
    data: Arc<Vec<u8>>,
    capture_ms: u16,
}

/// One JPEG capture loop shared by all JPEG clients.
struct JpegHub {
    latest: watch::Sender<Option<Arc<Frame>>>,
    subscribed: Notify,
}

struct App {
    config: ServerConfig,
    jpeg: Arc<JpegHub>,
    clients: Arc<Semaphore>,
    /// Bumped on input so idle capture loops wake up immediately.
    activity: watch::Sender<u64>,
}

/// Paces captures at the target rate, slowing down while nothing changes.
struct Pacer {
    interval: Duration,
    idle_after: u32,
    unchanged: u32,
    last: Option<Arc<Vec<u8>>>,
    last_start: Instant,
    activity: watch::Receiver<u64>,
}

impl Pacer {
    fn new(fps: u32, activity: watch::Receiver<u64>) -> Self {
        Self {
            interval: Duration::from_secs(1) / fps.max(1),
            idle_after: fps.max(2) / 2,
            unchanged: 0,
            last: None,
            last_start: Instant::now(),
            activity,
        }
    }

    async fn wait(&mut self) {
        tokio::time::sleep_until(self.last_start + self.interval).await;
        if self.unchanged >= self.idle_after {
            tokio::select! {
                () = tokio::time::sleep_until(self.last_start + IDLE_INTERVAL) => {}
                Ok(()) = self.activity.changed() => self.unchanged = 0,
            }
        }
        self.last_start = Instant::now();
    }

    /// Records a captured frame and reports whether it differs from the last.
    fn observe(&mut self, data: &Arc<Vec<u8>>) -> bool {
        let changed = self.last.as_ref() != Some(data);
        self.last = Some(data.clone());
        self.unchanged = if changed {
            0
        } else {
            self.unchanged.saturating_add(1)
        };
        changed
    }
}

type Captured = (Result<Vec<u8>>, u16);

/// Starts captures at the paced rate, overlapping them, and yields the results
/// in the order they were started.
struct Capturer {
    source: Arc<dyn FrameSource>,
    format: &'static str,
    pacer: Pacer,
    pending: FuturesOrdered<Pin<Box<dyn Future<Output = Captured> + Send>>>,
}

impl Capturer {
    fn new(source: Arc<dyn FrameSource>, format: &'static str, pacer: Pacer) -> Self {
        Self {
            source,
            format,
            pacer,
            pending: FuturesOrdered::new(),
        }
    }

    fn start(&mut self) {
        let (source, format) = (self.source.clone(), self.format);
        self.pending.push_back(Box::pin(async move {
            let start = Instant::now();
            let result = source.grab(format).await;
            (result, millis(start))
        }));
    }

    /// The next frame, with how long it took to capture.
    async fn next(&mut self) -> Result<(Arc<Vec<u8>>, u16)> {
        loop {
            let room = self.pending.len() < CAPTURE_DEPTH;
            tokio::select! {
                biased;
                Some((result, ms)) = self.pending.next() => return Ok((Arc::new(result?), ms)),
                () = self.pacer.wait(), if room => self.start(),
            }
        }
    }

    /// Drops captures in flight and forgets the last frame.
    fn reset(&mut self) {
        self.pending.clear();
        self.pacer.last = None;
    }
}

fn millis(since: Instant) -> u16 {
    u16::try_from(since.elapsed().as_millis()).unwrap_or(u16::MAX)
}

async fn jpeg_loop(
    hub: Arc<JpegHub>,
    source: Arc<dyn FrameSource>,
    fps: u32,
    activity: watch::Receiver<u64>,
) {
    let mut capturer = Capturer::new(source, "jpeg", Pacer::new(fps, activity));
    let mut last_error = String::new();
    loop {
        if hub.latest.receiver_count() == 0 {
            hub.latest.send_replace(None);
            capturer.reset();
            hub.subscribed.notified().await;
            continue;
        }
        match capturer.next().await {
            Ok((data, capture_ms)) => {
                if capturer.pacer.observe(&data) {
                    hub.latest
                        .send_replace(Some(Arc::new(Frame { data, capture_ms })));
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if msg != last_error {
                    eprintln!("capture: {msg}");
                    last_error = msg;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Builds the application router. Must be called inside a tokio runtime.
pub fn router(config: ServerConfig) -> Router {
    let jpeg = Arc::new(JpegHub {
        latest: watch::Sender::new(None),
        subscribed: Notify::new(),
    });
    let activity = watch::Sender::new(0);
    tokio::spawn(jpeg_loop(
        jpeg.clone(),
        config.source.clone(),
        config.fps,
        activity.subscribe(),
    ));
    let app = Arc::new(App {
        config,
        jpeg,
        clients: Arc::new(Semaphore::new(MAX_CLIENTS)),
        activity,
    });
    Router::new()
        .route("/", get(index))
        .route("/icon.svg", get(icon))
        .route("/manifest.webmanifest", get(manifest))
        .route("/ws", get(ws))
        .with_state(app)
}

async fn index() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        INDEX,
    )
}

async fn icon() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/svg+xml")], ICON)
}

async fn manifest() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        MANIFEST,
    )
}

/// Rejects cross-site WebSocket connections: browsers always send `Origin`, and
/// it must match the address the request was made to. Without a token we also
/// require a literal address or local name, which blocks DNS rebinding.
pub fn request_allowed(headers: &HeaderMap, auth: bool) -> bool {
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let Some(host) = text(header::HOST) else {
        return false;
    };
    if headers.contains_key(header::ORIGIN) {
        let origin = text(header::ORIGIN).and_then(|o| o.split_once("://"));
        if !origin.is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host)) {
            return false;
        }
    }
    if auth {
        return true;
    }
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    };
    name.parse::<IpAddr>().is_ok() || name == "localhost" || name.ends_with(".local")
}

#[derive(Deserialize)]
struct WsQuery {
    token: Option<String>,
    codec: Option<String>,
}

async fn ws(
    State(app): State<Arc<App>>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let expected = app.config.token.as_deref();
    if !validate_token(expected, query.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    if !request_allowed(&headers, expected.is_some()) {
        return (StatusCode::FORBIDDEN, "cross-origin request").into_response();
    }
    let Ok(permit) = app.clients.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many clients").into_response();
    };
    let h264 = app
        .config
        .h264
        .filter(|_| query.codec.as_deref() == Some("h264"));
    upgrade
        .max_message_size(16 * 1024)
        .on_upgrade(move |socket| async move {
            session(app, socket, h264).await;
            drop(permit);
        })
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum Control {
    Ack,
    Ping { t: f64 },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ClientMessage {
    Input(InputEvent),
    Control(Control),
}

fn json(value: serde_json::Value) -> Message {
    Message::text(value.to_string())
}

async fn session(app: Arc<App>, socket: WebSocket, h264: Option<H264Encoder>) {
    let (mut sink, mut stream) = socket.split();
    let (out, mut out_rx) = mpsc::channel::<Message>(2);
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let acked = watch::Sender::new(0u64);
    let hello = json(serde_json::json!({
        "type": "hello",
        "codec": if h264.is_some() { "h264" } else { "jpeg" },
        "h264": app.config.h264.is_some(),
        "fps": app.config.fps,
    }));
    if out.send(hello).await.is_err() {
        return;
    }

    let reader = async {
        while let Some(Ok(message)) = stream.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            match serde_json::from_str::<ClientMessage>(&text) {
                Ok(ClientMessage::Control(Control::Ack)) => acked.send_modify(|a| *a += 1),
                Ok(ClientMessage::Control(Control::Ping { t })) => {
                    let pong = json(serde_json::json!({"type": "pong", "t": t}));
                    if out.send(pong).await.is_err() {
                        break;
                    }
                }
                Ok(ClientMessage::Input(event)) => {
                    app.activity.send_modify(|n| *n += 1);
                    let droppable = matches!(event, InputEvent::PointerMove { .. });
                    let command = InputCommand::Event(event);
                    if droppable {
                        let _ = app.config.input.try_send(command);
                    } else if app.config.input.send(command).await.is_err() {
                        break;
                    }
                }
                Err(_) => {}
            }
        }
    };

    let video = async {
        match h264 {
            Some(encoder) => stream_h264(&app, encoder, &out, acked.subscribe()).await,
            None => stream_jpeg(&app, &out, acked.subscribe()).await,
        }
    };

    tokio::select! {
        () = reader => {}
        result = video => {
            if let Err(e) = result {
                eprintln!("stream: {e:#}");
                let msg = json(serde_json::json!({"type": "error", "message": format!("{e:#}")}));
                let _ = out.try_send(msg);
            }
        }
    }
    let _ = app.config.input.send(InputCommand::ReleaseAll).await;
    drop(out);
    let abort = writer.abort_handle();
    if tokio::time::timeout(Duration::from_secs(1), writer)
        .await
        .is_err()
    {
        abort.abort();
    }
}

fn packet(kind: u8, seq: u32, capture_ms: u16, payload: &[u8]) -> Message {
    let mut data = Vec::with_capacity(PACKET_HEADER + payload.len());
    data.push(kind);
    data.extend(seq.to_le_bytes());
    data.extend(capture_ms.to_le_bytes());
    data.extend_from_slice(payload);
    Message::binary(data)
}

async fn send(out: &mpsc::Sender<Message>, message: Message) -> Result<()> {
    out.send(message)
        .await
        .map_err(|_| anyhow!("client disconnected"))
}

async fn stream_jpeg(
    app: &App,
    out: &mpsc::Sender<Message>,
    mut acked: watch::Receiver<u64>,
) -> Result<()> {
    let mut frames = app.jpeg.latest.subscribe();
    frames.mark_changed();
    app.jpeg.subscribed.notify_one();
    let mut sent = 0u64;
    loop {
        frames.changed().await?;
        acked
            .wait_for(|a| sent.saturating_sub(*a) < JPEG_WINDOW)
            .await?;
        // Taken after the wait, so a slow client skips straight to the newest.
        let Some(frame) = frames.borrow_and_update().clone() else {
            continue;
        };
        sent += 1;
        let message = packet(PACKET_JPEG, sent as u32, frame.capture_ms, &frame.data);
        send(out, message).await?;
    }
}

async fn stream_h264(
    app: &App,
    codec: H264Encoder,
    out: &mpsc::Sender<Message>,
    mut acked: watch::Receiver<u64>,
) -> Result<()> {
    let source = &app.config.source;
    let first = source.grab("ppm").await?;
    let (width, height, _) = encoder::parse_ppm(&first)?;
    let mut ffmpeg = encoder::spawn_ffmpeg(codec, width, height, app.config.fps)?;
    let capture_ms = watch::Sender::new(0u16);

    let feed = async {
        let pacer = Pacer::new(app.config.fps, app.activity.subscribe());
        let mut capturer = Capturer::new(source.clone(), "ppm", pacer);
        let mut frame = Arc::new(first);
        let mut fed = 0u64;
        loop {
            let (w, h, pixels) = encoder::parse_ppm(&frame)?;
            if (w, h) != (width, height) {
                bail!("display size changed");
            }
            ffmpeg.stdin.write_all(pixels).await?;
            fed += 1;
            let waiting = Instant::now();
            // The timeout keeps frames trickling in case ffmpeg wants more
            // input before it emits anything.
            let room = acked.wait_for(|a| fed.saturating_sub(*a) < H264_WINDOW);
            if let Ok(closed) = tokio::time::timeout(Duration::from_millis(500), room).await {
                closed?;
            }
            // Prefetched frames are stale after a stall; do not send them.
            if waiting.elapsed() > IDLE_INTERVAL {
                capturer.reset();
            }
            let (next, ms) = capturer.next().await?;
            capturer.pacer.observe(&next);
            capture_ms.send_replace(ms);
            frame = next;
        }
    };

    let pump = async {
        let mut segments = SegmentReader::new(&mut ffmpeg.stdout);
        let mut seq = 0u32;
        while let Some(segment) = segments.next_segment().await? {
            let message = match segment {
                Segment::Init(data) => packet(PACKET_H264_INIT, 0, 0, &data),
                Segment::Media(data) => {
                    seq = seq.wrapping_add(1);
                    packet(PACKET_H264_MEDIA, seq, *capture_ms.borrow(), &data)
                }
            };
            send(out, message).await?;
        }
        Err::<(), _>(anyhow!("ffmpeg exited"))
    };

    tokio::select! {
        r = feed => r,
        r = pump => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(host: &str, origin: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, host.parse().unwrap());
        if let Some(o) = origin {
            h.insert(header::ORIGIN, o.parse().unwrap());
        }
        h
    }

    #[test]
    fn checks_origin_and_host() {
        let ok = headers("10.0.0.2:5920", Some("http://10.0.0.2:5920"));
        assert!(request_allowed(&ok, true));
        assert!(request_allowed(&ok, false));
        let evil = headers("10.0.0.2:5920", Some("https://evil.example"));
        assert!(!request_allowed(&evil, true));
        assert!(!request_allowed(
            &headers("10.0.0.2:5920", Some("null")),
            true
        ));
        let rebound = headers("evil.example:5920", Some("http://evil.example:5920"));
        assert!(!request_allowed(&rebound, false));
        assert!(request_allowed(&headers("[::1]:5920", None), false));
        assert!(request_allowed(&headers("box.local:5920", None), false));
        assert!(!request_allowed(&HeaderMap::new(), true));
    }

    fn frame(byte: u8) -> Arc<Vec<u8>> {
        Arc::new(vec![byte])
    }

    /// Later captures finishing first must not reorder frames.
    #[tokio::test(start_paused = true)]
    async fn capturer_overlaps_but_keeps_order() {
        #[derive(Default)]
        struct Uneven(std::sync::atomic::AtomicU8);
        impl FrameSource for Uneven {
            fn grab(&self, _: &'static str) -> GrabFuture<'_> {
                let n = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async move {
                    let delay = if n.is_multiple_of(3) { 90 } else { 40 };
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    Ok(vec![n])
                })
            }
        }
        let activity = watch::Sender::new(0);
        let pacer = Pacer::new(100, activity.subscribe());
        let mut c = Capturer::new(Arc::new(Uneven::default()), "jpeg", pacer);
        let start = Instant::now();
        for expected in 0..12 {
            assert_eq!(*c.next().await.unwrap().0, [expected]);
        }
        // Run one at a time these would need at least 680 ms.
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_idles_when_static_and_wakes_on_input() {
        let activity = watch::Sender::new(0);
        let mut p = Pacer::new(10, activity.subscribe());
        assert!(p.observe(&frame(1)));
        for _ in 0..5 {
            assert!(!p.observe(&frame(1)));
        }
        assert!(p.unchanged >= p.idle_after);
        activity.send_modify(|n| *n += 1);
        p.wait().await;
        assert!(p.observe(&frame(2)));
    }
}
