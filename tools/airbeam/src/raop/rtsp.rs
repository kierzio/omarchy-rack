//! Minimal RTSP/1.0 framing.

use std::fmt;

pub const MAX_HEADER: usize = 16 * 1024;
/// Large enough for cover art.
pub const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    Malformed(&'static str),
    TooLarge,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "malformed RTSP request: {why}"),
            Self::TooLarge => f.write_str("RTSP request too large"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses one request from the front of `buf`, returning it and the bytes consumed,
/// or `None` if more data is needed.
pub fn parse_request(buf: &[u8]) -> Result<Option<(Request, usize)>, ParseError> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buf.len() > MAX_HEADER { Err(ParseError::TooLarge) } else { Ok(None) };
    };
    if end > MAX_HEADER {
        return Err(ParseError::TooLarge);
    }
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| ParseError::Malformed("not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split_whitespace();
    let (Some(method), Some(uri), Some(version)) = (first.next(), first.next(), first.next()) else {
        return Err(ParseError::Malformed("bad request line"));
    };
    if !version.starts_with("RTSP/") && !version.starts_with("HTTP/") {
        return Err(ParseError::Malformed("unknown protocol"));
    }
    let mut request = Request { method: method.into(), uri: uri.into(), ..Default::default() };
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(ParseError::Malformed("bad header"))?;
        request.headers.push((name.trim().into(), value.trim().into()));
    }
    let length = match request.header("Content-Length") {
        Some(v) => v.parse::<usize>().map_err(|_| ParseError::Malformed("bad Content-Length"))?,
        None => 0,
    };
    if length > MAX_BODY {
        return Err(ParseError::TooLarge);
    }
    let total = end + 4 + length;
    if buf.len() < total {
        return Ok(None);
    }
    request.body = buf[end + 4..total].to_vec();
    Ok(Some((request, total)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16) -> Self {
        let reason = match status {
            200 => "OK",
            400 => "Bad Request",
            415 => "Unsupported Media Type",
            453 => "Not Enough Bandwidth",
            455 => "Method Not Valid in This State",
            461 => "Unsupported Transport",
            500 => "Internal Server Error",
            501 => "Not Implemented",
            _ => "Error",
        };
        Self { status, reason, headers: Vec::new(), body: Vec::new() }
    }

    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = format!("RTSP/1.0 {} {}\r\n", self.status, self.reason);
        for (name, value) in &self.headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        if !self.body.is_empty() {
            out.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_parse_with_body_and_pipelining() {
        let raw = b"SET_PARAMETER rtsp://h/1 RTSP/1.0\r\nCSeq: 7\r\nContent-Length: 5\r\n\r\nhelloOPTIONS * RTSP/1.0\r\n\r\n";
        let first_len = raw.len() - b"OPTIONS * RTSP/1.0\r\n\r\n".len();
        for cut in 0..first_len {
            assert_eq!(parse_request(&raw[..cut]).unwrap(), None, "cut {cut}");
        }
        let (req, used) = parse_request(raw).unwrap().unwrap();
        assert_eq!((req.method.as_str(), req.header("cseq"), req.body.as_slice()), ("SET_PARAMETER", Some("7"), &b"hello"[..]));
        assert_eq!(used, first_len);
        assert_eq!(parse_request(&raw[used..]).unwrap().unwrap().0.method, "OPTIONS");
    }

    #[test]
    fn rejects_garbage_and_oversize() {
        assert!(parse_request(b"nonsense\r\n\r\n").is_err());
        assert!(parse_request(b"A b RTSP/1.0\r\nContent-Length: x\r\n\r\n").is_err());
        assert_eq!(parse_request(b"A b RTSP/1.0\r\nContent-Length: 999999999\r\n\r\n"), Err(ParseError::TooLarge));
        assert_eq!(parse_request(&vec![b'a'; MAX_HEADER + 1]), Err(ParseError::TooLarge));
    }

    #[test]
    fn encodes_response() {
        let mut r = Response::new(200).with("CSeq", "3");
        r.body = b"ok".to_vec();
        assert_eq!(r.encode(), b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nContent-Length: 2\r\n\r\nok");
    }
}
