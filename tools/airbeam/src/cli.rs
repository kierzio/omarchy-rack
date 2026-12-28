//! Command-line definition.

use clap::{Args, Parser, Subcommand};
use std::net::SocketAddr;
use std::path::PathBuf;

pub const DEFAULT_NAME: &str = "Aurora";

#[derive(Debug, Parser)]
#[command(name = "airbeam", version, about = "AirPlay audio, phone webcam and clipboard mesh for Linux")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the AirPlay receiver, camera bridge and clipboard mesh together
    Up {
        /// Name shown to other devices
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Run the AirPlay (RAOP) audio receiver
    Airplay(AirplayArgs),
    /// Use a phone or Mac browser as a webcam
    Camera(CameraArgs),
    /// Sync clipboard and notifications with paired machines
    Mesh(MeshArgs),
    /// Manage the 256-bit pairing token
    Pair(PairArgs),
    /// Show service, dependency and peer status
    Status {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct AirplayArgs {
    /// RTSP port
    #[arg(long, default_value_t = 5000)]
    pub port: u16,
    #[arg(long, default_value = DEFAULT_NAME)]
    pub name: String,
    /// RSA private key (PEM) for Apple-Challenge and encrypted streams
    /// [default: ~/.config/airbeam/airport.pem if present]
    #[arg(long)]
    pub rsa_key: Option<PathBuf>,
    /// Advertised RAOP encryption types. Use "0" if a sender insists on encryption and you have no key
    #[arg(long, default_value = "0,1")]
    pub et: String,
    /// Write raw s16le stereo PCM to this file instead of PipeWire
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Do not publish over mDNS
    #[arg(long)]
    pub no_mdns: bool,
}

#[derive(Debug, Args)]
pub struct CameraArgs {
    /// HTTPS and HTTP port
    #[arg(long, default_value_t = 5960)]
    pub port: u16,
    /// Also feed frames to a v4l2loopback device, e.g. /dev/video10
    #[arg(long)]
    pub v4l2: Option<PathBuf>,
    /// Output size for --v4l2
    #[arg(long, default_value = "1280x720")]
    pub v4l2_size: String,
    /// TLS certificate chain (PEM) to use instead of the self-signed one
    #[arg(long, requires = "tls_key")]
    pub tls_cert: Option<PathBuf>,
    /// TLS private key (PEM)
    #[arg(long, requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct MeshArgs {
    /// TCP and UDP port
    #[arg(long, default_value_t = 5961)]
    pub port: u16,
    #[arg(long, default_value = DEFAULT_NAME)]
    pub name: String,
    /// Static peer ip:port (repeatable), in addition to mDNS discovery
    #[arg(long = "peer")]
    pub peers: Vec<SocketAddr>,
    /// Do not read or write the clipboard
    #[arg(long)]
    pub no_clipboard: bool,
    /// Do not publish or browse over mDNS
    #[arg(long)]
    pub no_mdns: bool,
    /// Send a notification with this title to all peers, then exit
    #[arg(long, value_name = "TITLE")]
    pub notify: Option<String>,
    /// Body for --notify
    #[arg(long, requires = "notify", default_value = "")]
    pub body: String,
    /// Ping all peers, then exit
    #[arg(long)]
    pub ping: bool,
}

#[derive(Debug, Args)]
#[group(multiple = false)]
pub struct PairArgs {
    /// Print the token (creating one if needed)
    #[arg(long)]
    pub print: bool,
    /// Adopt a token from another machine (64 hex characters; "-" reads stdin)
    #[arg(long, value_name = "TOKEN")]
    pub set: Option<String>,
    /// Replace the token with a fresh one
    #[arg(long)]
    pub rotate: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn default_ports() {
        let Command::Airplay(a) = Cli::parse_from(["airbeam", "airplay"]).command else { panic!() };
        assert_eq!(a.port, 5000);
        let Command::Camera(c) = Cli::parse_from(["airbeam", "camera"]).command else { panic!() };
        assert_eq!(c.port, 5960);
        let Command::Mesh(m) = Cli::parse_from(["airbeam", "mesh"]).command else { panic!() };
        assert_eq!(m.port, 5961);
    }

    #[test]
    fn pair_flags_are_exclusive() {
        assert!(Cli::try_parse_from(["airbeam", "pair", "--print", "--rotate"]).is_err());
    }
}
