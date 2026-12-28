//! Drives a real server on an ephemeral port with a synthetic frame source.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use ghost_display::encoder::{H264Encoder, on_path};
use ghost_display::input::{InputCommand, InputEvent};
use ghost_display::server::{
    FrameSource, GrabFuture, PACKET_H264_INIT, PACKET_H264_MEDIA, PACKET_HEADER, PACKET_JPEG,
    ServerConfig, router,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

/// Every frame differs from the previous one.
#[derive(Default)]
struct Synthetic(AtomicU8);

impl FrameSource for Synthetic {
    fn grab(&self, format: &'static str) -> GrabFuture<'_> {
        let n = self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            Ok(match format {
                "ppm" => {
                    let mut data = b"P6\n320 240\n255\n".to_vec();
                    data.resize(data.len() + 320 * 240 * 3, n.wrapping_mul(9));
                    data
                }
                _ => vec![0xFF, 0xD8, n, 0xFF, 0xD9],
            })
        })
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn serve(h264: Option<H264Encoder>) -> (String, mpsc::Receiver<InputCommand>) {
    let (input, rx) = mpsc::channel(64);
    let app = router(ServerConfig {
        token: Some("secret".into()),
        fps: 60,
        h264,
        source: Arc::new(Synthetic::default()),
        input,
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, rx)
}

async fn http_get(addr: &str, path: &str) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

async fn connect(addr: &str, query: &str, origin: Option<&str>) -> Result<Socket, u16> {
    let mut req = format!("ws://{addr}/ws?{query}")
        .into_client_request()
        .unwrap();
    if let Some(o) = origin {
        req.headers_mut().insert("origin", o.parse().unwrap());
    }
    match connect_async(req).await {
        Ok((socket, _)) => Ok(socket),
        Err(Error::Http(response)) => Err(response.status().as_u16()),
        Err(e) => panic!("unexpected error: {e}"),
    }
}

async fn next(ws: &mut Socket) -> Message {
    tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .expect("timed out")
        .expect("closed")
        .expect("socket error")
}

async fn next_json(ws: &mut Socket) -> serde_json::Value {
    loop {
        if let Message::Text(t) = next(ws).await {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

async fn next_packet(ws: &mut Socket) -> Vec<u8> {
    loop {
        if let Message::Binary(b) = next(ws).await {
            return b.to_vec();
        }
    }
}

async fn say(ws: &mut Socket, text: &str) {
    ws.send(Message::text(text.to_owned())).await.unwrap();
}

#[tokio::test]
async fn serves_the_web_app() {
    let (addr, _rx) = serve(None).await;
    let page = http_get(&addr, "/").await;
    assert!(page.starts_with("HTTP/1.1 200"));
    assert!(page.contains("referrer-policy: no-referrer"));
    assert!(page.contains("<canvas"));
    assert!(!page.contains("secret"));
    assert!(
        http_get(&addr, "/manifest.webmanifest")
            .await
            .contains("\"fullscreen\"")
    );
    assert!(http_get(&addr, "/icon.svg").await.contains("<svg"));
    assert!(http_get(&addr, "/nope").await.starts_with("HTTP/1.1 404"));
}

#[tokio::test]
async fn enforces_token_and_origin() {
    let (addr, _rx) = serve(None).await;
    assert_eq!(connect(&addr, "", None).await.err(), Some(401));
    assert_eq!(connect(&addr, "token=wrong!", None).await.err(), Some(401));
    let evil = Some("http://evil.example");
    assert_eq!(connect(&addr, "token=secret", evil).await.err(), Some(403));
    let own = format!("http://{addr}");
    assert!(connect(&addr, "token=secret", Some(&own)).await.is_ok());
}

#[tokio::test]
async fn streams_jpeg_and_receives_input() {
    let (addr, mut rx) = serve(None).await;
    // Asking for H.264 from a server without it falls back to JPEG.
    let mut ws = connect(&addr, "token=secret&codec=h264", None)
        .await
        .unwrap();
    let hello = next_json(&mut ws).await;
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["codec"], "jpeg");

    // Without acks the server stops after its in-flight window.
    let mut last_seq = 0;
    for expected in 1..=3u32 {
        let p = next_packet(&mut ws).await;
        assert_eq!(p[0], PACKET_JPEG);
        last_seq = u32::from_le_bytes(p[1..5].try_into().unwrap());
        assert_eq!(last_seq, expected);
        assert_eq!(&p[PACKET_HEADER..PACKET_HEADER + 2], [0xFF, 0xD8]);
    }
    let stalled = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    assert!(stalled.is_err(), "sent beyond the flow-control window");
    say(&mut ws, r#"{"type":"Ack"}"#).await;
    let p = next_packet(&mut ws).await;
    assert_eq!(
        u32::from_le_bytes(p[1..5].try_into().unwrap()),
        last_seq + 1
    );

    say(&mut ws, r#"{"type":"Ping","t":12.5}"#).await;
    let pong = next_json(&mut ws).await;
    assert_eq!((&pong["type"], &pong["t"]), (&"pong".into(), &12.5.into()));

    say(&mut ws, "not json").await;
    say(
        &mut ws,
        r#"{"type":"PointerDown","x":0.5,"y":0.25,"button":2}"#,
    )
    .await;
    assert_eq!(
        rx.recv().await.unwrap(),
        InputCommand::Event(InputEvent::PointerDown {
            x: 0.5,
            y: 0.25,
            button: 2
        })
    );
    ws.close(None).await.unwrap();
    assert_eq!(rx.recv().await.unwrap(), InputCommand::ReleaseAll);
}

#[tokio::test]
async fn streams_h264_fragments() {
    if !on_path("ffmpeg") {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let (addr, _rx) = serve(Some(H264Encoder::X264)).await;
    let mut ws = connect(&addr, "token=secret&codec=h264", None)
        .await
        .unwrap();
    assert_eq!(next_json(&mut ws).await["codec"], "h264");
    let init = next_packet(&mut ws).await;
    assert_eq!(init[0], PACKET_H264_INIT);
    assert_eq!(&init[PACKET_HEADER + 4..PACKET_HEADER + 8], b"ftyp");
    for _ in 0..12 {
        let media = next_packet(&mut ws).await;
        assert_eq!(media[0], PACKET_H264_MEDIA);
        assert_eq!(&media[PACKET_HEADER + 4..PACKET_HEADER + 8], b"moof");
        say(&mut ws, r#"{"type":"Ack"}"#).await;
    }
}
