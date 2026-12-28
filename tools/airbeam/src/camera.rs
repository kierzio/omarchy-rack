//! Continuity-camera bridge: a browser sends JPEG frames, we serve them as MJPEG.

use crate::{net, pairing, proc};
use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Extension, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{crypto::ring, ServerConfig};
use tokio_rustls::TlsAcceptor;

const PAGE: &str = include_str!("../assets/camera.html");
const MAX_FRAME: usize = 8 * 1024 * 1024;
const BOUNDARY: &str = "airbeamframe";
const FRESH: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Options {
    pub port: u16,
    pub v4l2: Option<PathBuf>,
    pub v4l2_size: String,
    /// Certificate chain and key to use instead of the self-signed pair.
    pub tls_cert: Option<(PathBuf, PathBuf)>,
}

#[derive(Debug, Clone)]
struct Frame {
    jpeg: Bytes,
    at: Instant,
}

pub struct Hub {
    token: String,
    frames: watch::Sender<Option<Frame>>,
    /// Bumped by each new WebSocket publisher; older ones then close.
    publisher: watch::Sender<u64>,
}

impl Hub {
    pub fn new(token: String) -> Arc<Self> {
        Arc::new(Self { token, frames: watch::channel(None).0, publisher: watch::channel(0).0 })
    }

    /// Accepts a frame if it looks like a JPEG.
    pub fn publish(&self, jpeg: Bytes) -> bool {
        let valid = jpeg.len() <= MAX_FRAME && jpeg.starts_with(&[0xff, 0xd8, 0xff]);
        if valid {
            self.frames.send_replace(Some(Frame { jpeg, at: Instant::now() }));
        }
        valid
    }

    fn latest(&self) -> Option<Bytes> {
        self.frames.borrow().as_ref().filter(|f| f.at.elapsed() < FRESH).map(|f| f.jpeg.clone())
    }
}

/// The remote address of the connection a request arrived on.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

pub fn token_for(key: &pairing::Key) -> String {
    pairing::hex(&key.derive("airbeam 2026 camera token v1")[..16])
}

fn has_token(hub: &Hub, query: &HashMap<String, String>) -> bool {
    // blake3::Hash compares in constant time.
    query
        .get("k")
        .is_some_and(|k| blake3::hash(k.as_bytes()) == blake3::hash(hub.token.as_bytes()))
}

/// Local programs may watch without the token. The Host check stops DNS rebinding.
fn may_view(hub: &Hub, query: &HashMap<String, String>, peer: Option<Extension<Peer>>, headers: &HeaderMap) -> bool {
    if has_token(hub, query) {
        return true;
    }
    let local_peer = peer.is_some_and(|Extension(p)| p.0.ip().to_canonical().is_loopback());
    let local_host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).is_some_and(|host| {
        let name = host.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map_or(host, |(h, _)| h);
        matches!(name, "localhost" | "127.0.0.1" | "[::1]")
    });
    local_peer && local_host
}

type Params = Query<HashMap<String, String>>;

pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon.svg", get(icon))
        .route("/healthz", get(|| async { "ok" }))
        .route("/ws", get(upgrade))
        .route("/frame", post(post_frame))
        .route("/mjpeg", get(mjpeg))
        .route("/snapshot.jpg", get(snapshot))
        .route("/status", get(status))
        .layer(DefaultBodyLimit::max(MAX_FRAME))
        .with_state(hub)
}

async fn page() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store"), (header::REFERRER_POLICY, "no-referrer")], Html(PAGE))
}

async fn manifest() -> impl IntoResponse {
    let json = r##"{"name":"AirBeam Camera","short_name":"AirBeam","start_url":"/","display":"standalone",
"background_color":"#0b0d12","theme_color":"#0b0d12","icons":[{"src":"/icon.svg","sizes":"any","type":"image/svg+xml"}]}"##;
    ([(header::CONTENT_TYPE, "application/manifest+json")], json)
}

async fn icon() -> impl IntoResponse {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="14" fill="#2f6feb"/><circle cx="32" cy="32" r="14" fill="none" stroke="#fff" stroke-width="6"/></svg>"##;
    ([(header::CONTENT_TYPE, "image/svg+xml")], svg)
}

async fn upgrade(State(hub): State<Arc<Hub>>, Query(query): Params, ws: WebSocketUpgrade) -> Response {
    if !has_token(&hub, &query) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .on_upgrade(move |socket| receive(socket, hub))
}

async fn receive(mut socket: WebSocket, hub: Arc<Hub>) {
    hub.publisher.send_modify(|g| *g += 1);
    let mut replaced = hub.publisher.subscribe();
    let mine = *replaced.borrow_and_update();
    println!("camera: device connected");
    loop {
        tokio::select! {
            // The guard `wait_for` returns must not live across an await.
            () = async { let _ = replaced.wait_for(|&g| g != mine).await; } => {
                let close = CloseFrame { code: 4000, reason: "replaced".into() };
                let _ = socket.send(Message::Close(Some(close))).await;
                break;
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Binary(jpeg))) => {
                    if !hub.publish(jpeg) {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
    }
    println!("camera: device disconnected");
}

async fn post_frame(State(hub): State<Arc<Hub>>, Query(query): Params, body: Bytes) -> StatusCode {
    if !has_token(&hub, &query) {
        StatusCode::UNAUTHORIZED
    } else if hub.publish(body) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    }
}

fn mjpeg_part(jpeg: &[u8]) -> Bytes {
    let head = format!("--{BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len());
    [head.as_bytes(), jpeg, b"\r\n"].concat().into()
}

async fn mjpeg(
    State(hub): State<Arc<Hub>>,
    Query(query): Params,
    peer: Option<Extension<Peer>>,
    headers: HeaderMap,
) -> Response {
    if !may_view(&hub, &query, peer, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut frames = hub.frames.subscribe();
    // Send a current frame straight away instead of waiting for the next.
    if hub.latest().is_some() {
        frames.mark_changed();
    }
    // A watch channel keeps only the newest frame, so slow viewers skip.
    let stream = futures_util::stream::unfold(frames, |mut frames| async move {
        loop {
            frames.changed().await.ok()?;
            let part = frames.borrow_and_update().as_ref().map(|f| mjpeg_part(&f.jpeg));
            if let Some(part) = part {
                return Some((Ok::<_, std::convert::Infallible>(part), frames));
            }
        }
    });
    (
        [
            (header::CONTENT_TYPE, format!("multipart/x-mixed-replace; boundary={BOUNDARY}")),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn snapshot(
    State(hub): State<Arc<Hub>>,
    Query(query): Params,
    peer: Option<Extension<Peer>>,
    headers: HeaderMap,
) -> Response {
    if !may_view(&hub, &query, peer, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match hub.latest() {
        Some(jpeg) => ([(header::CONTENT_TYPE, "image/jpeg")], jpeg).into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, "no camera connected").into_response(),
    }
}

async fn status(
    State(hub): State<Arc<Hub>>,
    Query(query): Params,
    peer: Option<Extension<Peer>>,
    headers: HeaderMap,
) -> Response {
    if !may_view(&hub, &query, peer, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let live = hub.latest();
    axum::Json(serde_json::json!({
        "live": live.is_some(),
        "frame_bytes": live.map_or(0, |f| f.len()),
    }))
    .into_response()
}

fn expired(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_none_or(|age| age > Duration::from_secs(365 * 86_400))
}

/// Returns a persisted self-signed certificate covering `names`, renewing when they change.
fn self_signed(dir: &Path, names: &[String]) -> Result<(PathBuf, PathBuf)> {
    let (cert_path, key_path, names_path) =
        (dir.join("camera-cert.pem"), dir.join("camera-key.pem"), dir.join("camera-names"));
    let wanted = names.join("\n");
    let current = std::fs::read_to_string(&names_path).is_ok_and(|n| n == wanted)
        && cert_path.exists()
        && key_path.exists()
        && !expired(&cert_path);
    if !current {
        let mut params = rcgen::CertificateParams::new(names.to_vec())?;
        params.distinguished_name.push(rcgen::DnType::CommonName, "AirBeam Camera");
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        // Apple platforms reject server certificates valid for much over a year.
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::days(1);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(397);
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        pairing::write_private(&cert_path, cert.pem().as_bytes())?;
        pairing::write_private(&key_path, key.serialize_pem().as_bytes())?;
        pairing::write_private(&names_path, wanted.as_bytes())?;
    }
    Ok((cert_path, key_path))
}

fn tls_acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor> {
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("reading {}", cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(key).with_context(|| format!("reading {}", key.display()))?;
    // ring is flagged for lacking post-quantum suites; irrelevant for a LAN self-signed cert,
    // and it avoids a C/CMake toolchain dependency.
    #[allow(deprecated)]
    let provider = ring::default_provider();
    let mut config = ServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn serve_http(io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static, router: Router) {
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(15))
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(router))
        .with_upgrades()
        .await;
}

/// Serves TLS and plain HTTP on one port, told apart by the first byte.
async fn serve_connection(stream: TcpStream, peer: SocketAddr, tls: TlsAcceptor, app: Router, port: u16) {
    let mut first = [0u8; 1];
    let peeked = tokio::time::timeout(Duration::from_secs(10), stream.peek(&mut first)).await;
    if !matches!(peeked, Ok(Ok(1))) {
        return;
    }
    let app = app.layer(Extension(Peer(peer)));
    if first[0] == 0x16 {
        if let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(10), tls.accept(stream)).await {
            serve_http(stream, app).await;
        }
    } else if peer.ip().to_canonical().is_loopback() {
        serve_http(stream, app).await;
    } else {
        // Never carry the token or video over the LAN in clear text.
        let Ok(local) = stream.local_addr() else { return };
        let host = match local.ip().to_canonical() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        let redirect = Router::new().fallback(move |uri: Uri| async move {
            let path = uri.path_and_query().map_or("/", |p| p.as_str());
            Redirect::temporary(&format!("https://{host}:{port}{path}"))
        });
        serve_http(stream, redirect).await;
    }
}

fn parse_size(size: &str) -> Result<(u32, u32)> {
    let parsed = size.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
    match parsed {
        Some((w, h)) if (16..=7680).contains(&w) && (16..=4320).contains(&h) && w % 2 == 0 && h % 2 == 0 => Ok((w, h)),
        _ => anyhow::bail!("--v4l2-size must look like 1280x720 with even dimensions"),
    }
}

/// Feeds frames to a v4l2loopback device through ffmpeg, restarting it if it dies.
async fn feed_v4l2(hub: Arc<Hub>, device: PathBuf, (width, height): (u32, u32)) {
    let filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,\
         pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,format=yuv420p"
    );
    let mut frames = hub.frames.subscribe();
    let mut ffmpeg: Option<tokio::process::Child> = None;
    while frames.changed().await.is_ok() {
        let Some(jpeg) = frames.borrow_and_update().as_ref().map(|f| f.jpeg.clone()) else { continue };
        if ffmpeg.is_none() {
            let mut command = tokio::process::Command::new("ffmpeg");
            command
                .args(["-hide_banner", "-loglevel", "error", "-fflags", "nobuffer"])
                .args(["-use_wallclock_as_timestamps", "1", "-f", "mjpeg", "-i", "pipe:0"])
                .args(["-vf", &filter, "-f", "v4l2"])
                .arg(&device)
                .stdin(std::process::Stdio::piped())
                .kill_on_drop(true);
            proc::die_with_parent(command.as_std_mut());
            match command.spawn() {
                Ok(child) => ffmpeg = Some(child),
                Err(e) => {
                    eprintln!("camera: cannot start ffmpeg: {e}");
                    return;
                }
            }
        }
        let written = match ffmpeg.as_mut().and_then(|c| c.stdin.as_mut()) {
            Some(stdin) => stdin.write_all(&jpeg).await.is_ok(),
            None => false,
        };
        if !written {
            eprintln!("camera: ffmpeg stopped; retrying");
            ffmpeg = None;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

fn print_qr(url: &str) {
    use qrcode::render::unicode::Dense1x2;
    match qrcode::QrCode::new(url) {
        Ok(code) => println!(
            "{}",
            // Inverted so dark terminals show dark modules on a light field.
            code.render::<Dense1x2>()
                .dark_color(Dense1x2::Light)
                .light_color(Dense1x2::Dark)
                .build()
        ),
        Err(e) => eprintln!("camera: cannot draw QR code: {e}"),
    }
}

pub async fn run(options: Options) -> Result<()> {
    let size = parse_size(&options.v4l2_size)?;
    let hub = Hub::new(token_for(&pairing::load_or_create()?));
    let ip = net::lan_ip();
    let (cert, key) = match &options.tls_cert {
        Some(pair) => pair.clone(),
        None => {
            let names = [ip.to_string(), format!("{}.local", net::hostname()), "localhost".into(), "127.0.0.1".into()];
            let mut names = names.to_vec();
            names.dedup();
            self_signed(&pairing::config_dir()?, &names)?
        }
    };
    let tls = tls_acceptor(&cert, &key)?;
    let listener = net::listen_all(options.port)
        .await
        .with_context(|| format!("camera: cannot listen on port {}", options.port))?;

    let mut tasks = JoinSet::new();
    if let Some(device) = options.v4l2.clone() {
        anyhow::ensure!(device.exists(), "{} does not exist (load v4l2loopback first)", device.display());
        anyhow::ensure!(proc::has_tool("ffmpeg"), "--v4l2 needs ffmpeg");
        tasks.spawn(feed_v4l2(hub.clone(), device, size));
    }

    let url = format!("https://{ip}:{}/#k={}", options.port, hub.token);
    println!("camera: scan with your iPhone, then accept the certificate warning once:\n");
    print_qr(&url);
    println!("camera: {url}");
    println!("camera: video at http://127.0.0.1:{}/mjpeg", options.port);

    let app = router(hub);
    let slots = Arc::new(Semaphore::new(64));
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    eprintln!("camera: accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
            Some(_) = tasks.join_next() => continue,
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let (tls, app, port) = (tls.clone(), app.clone(), options.port);
        tasks.spawn(async move {
            let _slot = slot;
            serve_connection(stream, peer, tls, app, port).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::Request;
    use futures_util::{SinkExt, StreamExt};
    use tower::ServiceExt;

    const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 1, 2, 3, 0xff, 0xd9];

    async fn send(app: &Router, method: &str, uri: &str, body: &[u8], peer: &str) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Host", "localhost:5960")
            .extension(Peer(peer.parse().unwrap()))
            .body(Body::from(body.to_vec()))
            .unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    const LOCAL: &str = "127.0.0.1:1000";
    const REMOTE: &str = "192.168.1.50:1000";

    #[tokio::test]
    async fn page_manifest_and_health() {
        let app = router(Hub::new("tok".into()));
        let page = send(&app, "GET", "/", b"", REMOTE).await;
        assert_eq!(page.status(), 200);
        let html = to_bytes(page.into_body(), usize::MAX).await.unwrap();
        assert!(std::str::from_utf8(&html).unwrap().contains("getUserMedia"));
        for uri in ["/manifest.webmanifest", "/icon.svg", "/healthz"] {
            assert_eq!(send(&app, "GET", uri, b"", REMOTE).await.status(), 200, "{uri}");
        }
    }

    #[tokio::test]
    async fn frames_require_the_token() {
        let app = router(Hub::new("tok".into()));
        assert_eq!(send(&app, "POST", "/frame?k=bad", JPEG, LOCAL).await.status(), 401);
        assert_eq!(send(&app, "POST", "/frame?k=tok", b"not a jpeg", REMOTE).await.status(), 415);
        assert_eq!(send(&app, "GET", "/snapshot.jpg", b"", LOCAL).await.status(), 503);
        assert_eq!(send(&app, "POST", "/frame?k=tok", JPEG, REMOTE).await.status(), 204);
        assert_eq!(send(&app, "GET", "/snapshot.jpg", b"", REMOTE).await.status(), 401);
        assert_eq!(send(&app, "GET", "/mjpeg", b"", REMOTE).await.status(), 401);
        assert_eq!(send(&app, "GET", "/status?k=tok", b"", REMOTE).await.status(), 200);
        let snap = send(&app, "GET", "/snapshot.jpg", b"", LOCAL).await;
        assert_eq!(to_bytes(snap.into_body(), usize::MAX).await.unwrap(), JPEG);
    }

    #[tokio::test]
    async fn loopback_with_foreign_host_is_refused() {
        let app = router(Hub::new("tok".into()));
        let request = Request::builder()
            .uri("/status")
            .header("Host", "evil.example:5960")
            .extension(Peer(LOCAL.parse().unwrap()))
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(request).await.unwrap().status(), 401);
    }

    #[tokio::test]
    async fn mjpeg_streams_parts() {
        let hub = Hub::new("tok".into());
        assert!(hub.publish(Bytes::from_static(JPEG)));
        let response = send(&router(hub), "GET", "/mjpeg", b"", LOCAL).await;
        assert!(response.headers()["content-type"].to_str().unwrap().starts_with("multipart/x-mixed-replace"));
        let first = response.into_body().into_data_stream().next().await.unwrap().unwrap();
        assert_eq!(first, mjpeg_part(JPEG));
    }

    #[test]
    fn certificate_is_reused_until_names_change() {
        let dir = std::env::temp_dir().join(format!("airbeam-cert-{}", std::process::id()));
        let names = vec!["127.0.0.1".to_string()];
        let (cert, key) = self_signed(&dir, &names).unwrap();
        let first = std::fs::read(&cert).unwrap();
        self_signed(&dir, &names).unwrap();
        assert_eq!(std::fs::read(&cert).unwrap(), first);
        tls_acceptor(&cert, &key).unwrap();
        self_signed(&dir, &["localhost".to_string()]).unwrap();
        assert_ne!(std::fs::read(&cert).unwrap(), first);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn websocket_over_tls_port_and_newest_publisher_wins() {
        use tokio_tungstenite::tungstenite::Message as Ws;

        let hub = Hub::new("tok".into());
        let dir = std::env::temp_dir().join(format!("airbeam-ws-{}", std::process::id()));
        let (cert, key) = self_signed(&dir, &["localhost".to_string()]).unwrap();
        let tls = tls_acceptor(&cert, &key).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(hub.clone());
        let server = tokio::spawn(async move {
            loop {
                let (stream, peer) = listener.accept().await.unwrap();
                tokio::spawn(serve_connection(stream, peer, tls.clone(), app.clone(), address.port()));
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(tokio_tungstenite::connect_async(format!("ws://{address}/ws?k=no")).await.is_err());
        let url = format!("ws://{address}/ws?k=tok");
        let (mut first, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let mut frames = hub.frames.subscribe();
        first.send(Ws::binary(JPEG.to_vec())).await.unwrap();
        frames.changed().await.unwrap();
        assert_eq!(hub.latest().unwrap(), JPEG);

        let (_second, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(2), first.next()).await.unwrap();
        let Some(Ok(Ws::Close(Some(close)))) = closed else { panic!("{closed:?}") };
        assert_eq!(close.reason.as_str(), "replaced");
        server.abort();
    }

    #[test]
    fn v4l2_sizes() {
        assert_eq!(parse_size("1280x720").unwrap(), (1280, 720));
        for bad in ["", "1280", "1281x720", "0x0", "ax b"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }
}
