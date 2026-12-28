//! Pairing: ephemeral tokens, the pairing URL and its terminal QR code.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};

use anyhow::{Result, anyhow};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;

/// Generates a random 128-bit token as hex.
pub fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no system randomness: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Checks a presented token. `expected = None` means auth is disabled.
/// The comparison time does not depend on where the strings differ.
pub fn validate_token(expected: Option<&str>, presented: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Some(presented) = presented else {
        return false;
    };
    if expected.is_empty() || expected.len() != presented.len() {
        return false;
    }
    let diff = expected
        .bytes()
        .zip(presented.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    std::hint::black_box(diff) == 0
}

/// The address other devices on the LAN most likely reach us on: the source
/// address of the default route. Connecting a UDP socket sends no packets.
pub fn lan_ip() -> IpAddr {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |a| a.ip())
}

pub fn pairing_url(ip: IpAddr, port: u16, token: Option<&str>) -> String {
    let host = std::net::SocketAddr::new(ip, port);
    match token {
        Some(t) => format!("http://{host}/?token={t}"),
        None => format!("http://{host}/"),
    }
}

/// Renders a half-block QR code. With `color`, each line is forced to black on
/// white so it scans regardless of the terminal theme.
pub fn render(data: &str, color: bool) -> Result<String> {
    let art = QrCode::new(data.as_bytes())?
        .render::<Dense1x2>()
        .quiet_zone(true)
        .build();
    Ok(art
        .lines()
        .map(|l| {
            if color {
                format!("\x1b[38;5;16;48;5;231m{l}\x1b[0m\n")
            } else {
                format!("{l}\n")
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_hex() {
        let (a, b) = (generate_token().unwrap(), generate_token().unwrap());
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn validates_tokens() {
        assert!(validate_token(Some("abc"), Some("abc")));
        assert!(!validate_token(Some("abc"), Some("abd")));
        assert!(!validate_token(Some("abc"), Some("ab")));
        assert!(!validate_token(Some("abc"), None));
        assert!(!validate_token(Some(""), Some("")));
        assert!(validate_token(None, None));
    }

    #[test]
    fn builds_urls_and_qr() {
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        let url = pairing_url(ip, 5920, Some("t0k"));
        assert_eq!(url, "http://192.168.1.5:5920/?token=t0k");
        assert_eq!(pairing_url(ip, 80, None), "http://192.168.1.5:80/");
        let art = render(&url, false).unwrap();
        assert!(art.contains('█') && art.lines().count() > 10);
        assert!(render(&url, true).unwrap().starts_with("\x1b["));
    }
}
