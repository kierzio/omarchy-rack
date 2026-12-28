//! The RTSP request/response state machine for one sender connection.

use super::metadata::{self, Track};
use super::rtsp::{Request, Response};
use super::sdp::{self, StreamConfig};
use super::crypto;
use rsa::RsaPrivateKey;
use std::net::IpAddr;
use std::sync::Arc;

/// AES key and IV for an encrypted stream.
pub type Cipher = ([u8; 16], [u8; 16]);

/// Ports the sender listens on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientPorts {
    pub audio: Option<u16>,
    pub control: Option<u16>,
    pub timing: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerPorts {
    pub audio: u16,
    pub control: u16,
    pub timing: u16,
}

#[derive(Debug)]
pub enum SetupError {
    /// Another sender is already playing.
    Busy,
    Failed(anyhow::Error),
}

/// Side effects the state machine asks for.
pub trait Backend {
    fn setup(
        &mut self,
        stream: &StreamConfig,
        cipher: Option<Cipher>,
        client: ClientPorts,
    ) -> Result<ServerPorts, SetupError>;
    fn flush(&mut self, next_sequence: Option<u16>);
    fn set_volume(&mut self, db: f32);
    fn metadata(&mut self, track: Track);
    fn teardown(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Announced,
    Ready,
    Recording,
}

pub struct Identity {
    pub mac: [u8; 6],
    pub local_ip: IpAddr,
    pub key: Option<Arc<RsaPrivateKey>>,
}

pub struct Session<B> {
    pub state: State,
    pub backend: B,
    identity: Identity,
    stream: Option<(StreamConfig, Option<Cipher>)>,
    volume_db: f32,
}

pub fn parse_transport(value: &str) -> Option<ClientPorts> {
    let mut parts = value.split(';').map(str::trim);
    let profile = parts.next()?;
    if !matches!(profile, "RTP/AVP" | "RTP/AVP/UDP") {
        return None;
    }
    let mut ports = ClientPorts::default();
    for part in parts {
        let Some((name, value)) = part.split_once('=') else { continue };
        let port = || value.split('-').next().and_then(|p| p.parse::<u16>().ok()).filter(|&p| p != 0);
        match name {
            "client_port" => ports.audio = port(),
            "control_port" => ports.control = port(),
            "timing_port" => ports.timing = port(),
            _ => {}
        }
    }
    Some(ports)
}

impl<B: Backend> Session<B> {
    pub fn new(identity: Identity, backend: B) -> Self {
        Self { state: State::Idle, backend, identity, stream: None, volume_db: 0.0 }
    }

    pub fn handle(&mut self, request: &Request) -> Response {
        let mut response = self.dispatch(request);
        if let Some(cseq) = request.header("CSeq") {
            response.headers.insert(0, ("CSeq", cseq.to_string()));
        }
        response = response.with("Server", "AirTunes/105.1");
        if let (Some(challenge), Some(key)) = (request.header("Apple-Challenge"), &self.identity.key) {
            match crypto::apple_response(key, challenge, self.identity.local_ip, self.identity.mac) {
                Ok(value) => response = response.with("Apple-Response", value),
                Err(e) => eprintln!("airplay: bad Apple-Challenge: {e:#}"),
            }
        }
        response
    }

    fn dispatch(&mut self, request: &Request) -> Response {
        match request.method.as_str() {
            "OPTIONS" => Response::new(200).with(
                "Public",
                "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER",
            ),
            "ANNOUNCE" => self.announce(request),
            "SETUP" => self.setup(request),
            "RECORD" => match self.state {
                State::Ready | State::Recording => {
                    self.state = State::Recording;
                    Response::new(200).with("Audio-Latency", "11025")
                }
                _ => Response::new(455),
            },
            "FLUSH" | "PAUSE" => match self.state {
                State::Ready | State::Recording => {
                    let next = request.header("RTP-Info").and_then(|info| {
                        info.split(';').find_map(|p| p.trim().strip_prefix("seq=")?.parse().ok())
                    });
                    self.backend.flush(next);
                    Response::new(200)
                }
                _ => Response::new(455),
            },
            "SET_PARAMETER" => self.set_parameter(request),
            "GET_PARAMETER" => {
                let mut response = Response::new(200);
                if String::from_utf8_lossy(&request.body).contains("volume") {
                    response = response.with("Content-Type", "text/parameters");
                    response.body = format!("volume: {:.6}\r\n", self.volume_db).into_bytes();
                }
                response
            }
            "TEARDOWN" => {
                self.close();
                Response::new(200).with("Connection", "close")
            }
            _ => Response::new(501),
        }
    }

    fn announce(&mut self, request: &Request) -> Response {
        if matches!(self.state, State::Ready | State::Recording) {
            return Response::new(455);
        }
        let parsed = std::str::from_utf8(&request.body)
            .map_err(anyhow::Error::from)
            .and_then(sdp::parse)
            .and_then(|stream| {
                let cipher = match (&stream.rsa_aes_key, stream.aes_iv, &self.identity.key) {
                    (Some(wrapped), Some(iv), Some(key)) => Some((crypto::unwrap_aes_key(key, wrapped)?, iv)),
                    (Some(_), _, None) => anyhow::bail!(
                        "sender chose RSA encryption but no key is loaded (see --rsa-key, or run with --et 0)"
                    ),
                    _ => None,
                };
                Ok((stream, cipher))
            });
        match parsed {
            Ok(stream) => {
                self.stream = Some(stream);
                self.state = State::Announced;
                Response::new(200)
            }
            Err(e) => {
                eprintln!("airplay: rejected ANNOUNCE: {e:#}");
                Response::new(415)
            }
        }
    }

    fn setup(&mut self, request: &Request) -> Response {
        let (State::Announced, Some((stream, cipher))) = (self.state, &self.stream) else {
            return Response::new(455);
        };
        let Some(client) = request.header("Transport").and_then(parse_transport) else {
            return Response::new(461);
        };
        match self.backend.setup(stream, *cipher, client) {
            Ok(server) => {
                let mut transport = "RTP/AVP/UDP;unicast;mode=record".to_string();
                match client.audio {
                    // Standard RTSP clients expect their ports echoed and an RTP/RTCP pair.
                    Some(port) => transport.push_str(&format!(
                        ";client_port={}-{};server_port={}-{}",
                        port, port.saturating_add(1), server.audio, server.control
                    )),
                    None => transport.push_str(&format!(";server_port={}", server.audio)),
                }
                transport.push_str(&format!(";control_port={};timing_port={}", server.control, server.timing));
                self.state = State::Ready;
                Response::new(200)
                    .with("Transport", transport)
                    .with("Session", "1")
                    .with("Audio-Jack-Status", "connected; type=analog")
            }
            Err(SetupError::Busy) => Response::new(453),
            Err(SetupError::Failed(e)) => {
                eprintln!("airplay: SETUP failed: {e:#}");
                Response::new(500)
            }
        }
    }

    fn set_parameter(&mut self, request: &Request) -> Response {
        let content_type = request.header("Content-Type").unwrap_or_default();
        if content_type.starts_with("text/parameters") {
            for line in String::from_utf8_lossy(&request.body).lines() {
                if let Some(value) = line.strip_prefix("volume:") {
                    let Ok(db) = value.trim().parse::<f32>() else { return Response::new(400) };
                    self.volume_db = db;
                    self.backend.set_volume(db);
                }
            }
        } else if content_type == "application/x-dmap-tagged" {
            let track = metadata::parse_dmap(&request.body);
            if track != Track::default() {
                self.backend.metadata(track);
            }
        }
        // Artwork and progress are accepted and ignored.
        Response::new(200)
    }

    /// Releases the stream; also used when the connection drops.
    pub fn close(&mut self) {
        if matches!(self.state, State::Ready | State::Recording) {
            self.backend.teardown();
        }
        self.stream = None;
        self.state = State::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raop::rtsp::parse_request;

    #[derive(Default)]
    struct Mock {
        log: Vec<String>,
        busy: bool,
    }

    impl Backend for Mock {
        fn setup(&mut self, s: &StreamConfig, _: Option<Cipher>, c: ClientPorts) -> Result<ServerPorts, SetupError> {
            if self.busy {
                return Err(SetupError::Busy);
            }
            self.log.push(format!("setup {} {:?}", s.sample_rate, c.control));
            Ok(ServerPorts { audio: 6001, control: 6002, timing: 6003 })
        }
        fn flush(&mut self, n: Option<u16>) {
            self.log.push(format!("flush {n:?}"));
        }
        fn set_volume(&mut self, db: f32) {
            self.log.push(format!("volume {db}"));
        }
        fn metadata(&mut self, t: Track) {
            self.log.push(format!("track {:?}", t.title));
        }
        fn teardown(&mut self) {
            self.log.push("teardown".into());
        }
    }

    fn session(mock: Mock) -> Session<Mock> {
        Session::new(Identity { mac: [0; 6], local_ip: "127.0.0.1".parse().unwrap(), key: None }, mock)
    }

    fn request(method: &str, headers: &str, body: &str) -> Request {
        let raw = format!(
            "{method} rtsp://x/1 RTSP/1.0\r\nCSeq: 9\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        parse_request(raw.as_bytes()).unwrap().unwrap().0
    }

    const SDP: &str = "m=audio 0 RTP/AVP 96\r\na=rtpmap:96 L16/44100/2\r\n";
    const TRANSPORT: &str = "Transport: RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=5001;timing_port=5002\r\n";

    #[test]
    fn full_lifecycle() {
        let mut s = session(Mock::default());
        let options = s.handle(&request("OPTIONS", "Apple-Challenge: AAAA\r\n", ""));
        assert_eq!(options.header("CSeq"), Some("9"));
        assert!(options.header("Public").unwrap().contains("ANNOUNCE"));
        assert!(options.header("Apple-Response").is_none(), "no key loaded");

        assert_eq!(s.handle(&request("SETUP", TRANSPORT, "")).status, 455);
        assert_eq!(s.handle(&request("RECORD", "", "")).status, 455);
        assert_eq!(s.handle(&request("ANNOUNCE", "", SDP)).status, 200);
        let setup = s.handle(&request("SETUP", TRANSPORT, ""));
        assert_eq!(
            setup.header("Transport"),
            Some("RTP/AVP/UDP;unicast;mode=record;server_port=6001;control_port=6002;timing_port=6003")
        );
        assert_eq!(s.handle(&request("RECORD", "", "")).status, 200);
        assert_eq!(s.state, State::Recording);
        assert_eq!(s.handle(&request("ANNOUNCE", "", SDP)).status, 455);
        s.handle(&request("SET_PARAMETER", "Content-Type: text/parameters\r\n", "volume: -12.5\r\n"));
        let got = s.handle(&request("GET_PARAMETER", "", "volume\r\n"));
        assert_eq!(got.body, b"volume: -12.500000\r\n");
        s.handle(&request("FLUSH", "RTP-Info: seq=42;rtptime=1\r\n", ""));
        assert_eq!(s.handle(&request("TEARDOWN", "", "")).status, 200);
        assert_eq!(s.state, State::Idle);
        assert_eq!(s.backend.log, ["setup 44100 Some(5001)", "volume -12.5", "flush Some(42)", "teardown"]);
    }

    #[test]
    fn standard_client_ports_are_echoed() {
        let mut s = session(Mock::default());
        s.handle(&request("ANNOUNCE", "", SDP));
        let r = s.handle(&request("SETUP", "Transport: RTP/AVP/UDP;unicast;client_port=7000-7001\r\n", ""));
        assert!(r.header("Transport").unwrap().contains("client_port=7000-7001;server_port=6001-6002"));
    }

    #[test]
    fn errors() {
        let mut s = session(Mock { busy: true, ..Default::default() });
        assert_eq!(s.handle(&request("ANNOUNCE", "", "junk")).status, 415);
        let encrypted = format!("{SDP}a=rsaaeskey:AAAA\r\na=aesiv:AAECAwQFBgcICQoLDA0ODw\r\n");
        assert_eq!(s.handle(&request("ANNOUNCE", "", &encrypted)).status, 415);
        s.handle(&request("ANNOUNCE", "", SDP));
        assert_eq!(s.handle(&request("SETUP", "Transport: RTP/AVP/TCP;interleaved=0-1\r\n", "")).status, 461);
        assert_eq!(s.handle(&request("SETUP", TRANSPORT, "")).status, 453);
        assert_eq!(s.handle(&request("POST", "", "")).status, 501);
    }
}
