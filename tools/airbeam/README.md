# airbeam

Apple-friendly LAN bridges for Linux, in one Rust binary:

| Command | What it does | Port |
|---|---|---|
| `airbeam airplay` | RAOP (AirPlay 1) audio receiver playing into PipeWire | TCP 5000, UDP 6001–6030 |
| `airbeam camera` | Use an iPhone or Mac browser as a webcam | TCP 5960 |
| `airbeam mesh` | Encrypted clipboard and notification sync | TCP + UDP 5961 |
| `airbeam up` | All three at once | |

Not affiliated with or endorsed by Apple.

## What works, and what does not

Read this before relying on it.

- **AirPlay is the classic RAOP audio protocol, not AirPlay 2.** There is no AirPlay 2
  pairing, buffered audio, multi-room timing or video. Senders that only speak AirPlay 2
  will not work.
- **Apple senders generally want an AirPort Express RSA key**, which airbeam does not ship.
  Without one it cannot answer `Apple-Challenge` or decrypt RSA-encrypted streams, so
  iPhones and Macs may refuse to connect. If you have a key you are entitled to use, see
  [RSA key](#rsa-key).
- **FairPlay is not supported.**
- **Tested with:** `ffmpeg` as an RTSP sender (L16), headless Chrome with a fake camera,
  and two local mesh processes. ALAC, encryption, retransmission and volume are covered by
  synthetic tests only or not at all against real senders. No iPhone, Mac, v4l2loopback
  device or two-machine setup has been tested. macOS builds of the mesh are untested.
- "Continuity Camera" here means a browser streaming JPEG frames. It is not Apple's feature,
  carries no audio, and needs the page to stay in the foreground.

## Install

Needs Rust (stable), a running `avahi-daemon`, and:

| Feature | Programs |
|---|---|
| AirPlay | `avahi-publish-service`, `pw-cat` |
| Mesh | `avahi-browse`, `wl-copy`, `wl-paste`, `notify-send` (`pbcopy`, `pbpaste` on macOS) |
| `camera --v4l2` | `ffmpeg`, v4l2loopback |

```sh
cargo build --release
install -Dm755 target/release/airbeam ~/.local/bin/airbeam
airbeam status
```

## Firewall

Omarchy enables `ufw`, which blocks incoming connections. airbeam does not change firewall
rules. To allow your LAN (adjust the subnet):

```sh
LAN=192.168.1.0/24
sudo ufw allow from $LAN to any port 5000,5960,5961 proto tcp
sudo ufw allow from $LAN to any port 5961,6001:6030 proto udp
```

`ufw` permits mDNS by default. These rules cover IPv4 only.

## AirPlay

```sh
airbeam airplay --name Aurora            # --port 5000
airbeam airplay --output capture.pcm     # s16le stereo to a file instead of speakers
```

Supports PCM L16 and 16/24-bit ALAC (output is 16-bit), volume, track notifications, packet
reordering and retransmit requests. One sender plays at a time; others get
`453 Not Enough Bandwidth`. Like any passwordless speaker, **anyone on your LAN can play to
it** while it runs.

The advertised encryption types default to `et=0,1`. Some senders (PipeWire's RAOP sink
among them) pick RSA when offered it. Without a key that fails, so advertise only
unencrypted audio:

```sh
airbeam airplay --et 0
```

### RSA key

Place an unencrypted PEM private key at `~/.config/airbeam/airport.pem` (mode 0600), or pass
`--rsa-key PATH`. `airbeam up` only looks at the default path.

## Camera

```sh
airbeam camera
```

Scan the QR code with the phone. The certificate is self-signed, so accept the browser
warning once ("Show Details" → "visit this website" in Safari); browsers only allow camera
access over HTTPS. Then press **Start camera**. Add to Home Screen for an app-like window.

Consume the video on this machine:

```sh
ffplay -f mpjpeg http://127.0.0.1:5960/mjpeg
curl -o shot.jpg http://127.0.0.1:5960/snapshot.jpg
```

To appear as a webcam in other apps (which PipeWire also picks up):

```sh
sudo modprobe v4l2loopback video_nr=10 card_label=AirBeam exclusive_caps=1
airbeam camera --v4l2 /dev/video10 --v4l2-size 1280x720
```

`--tls-cert` and `--tls-key` accept a certificate your devices already trust, for example
from `mkcert`.

The link contains a token derived from the pairing key; anyone holding it can send or watch
video. Processes on this machine can watch without it. Plain HTTP from other hosts is
redirected to HTTPS. `airbeam pair --rotate` invalidates old links.

## Mesh

On the first machine:

```sh
airbeam pair --print
```

On each other machine (reading from stdin keeps the token out of shell history):

```sh
airbeam pair --set -      # paste the token, press Enter
airbeam mesh
```

Peers with the same key find each other over mDNS. Use `--peer ip:port` where multicast
does not reach.

```sh
airbeam mesh --ping
airbeam mesh --notify "Build finished" --body "All green"
```

These one-shot commands skip the local machine during discovery.

Only text up to 1 MiB is synced. On Linux, clipboard entries that password managers mark as
secret are not sent. Everything you copy otherwise goes to every paired machine while the
mesh runs; `--no-clipboard` turns that off.

### Protocol

```
frame = "ABM1" || nonce[24] || XChaCha20-Poly1305(key, JSON envelope, aad = "ABM1")
key   = BLAKE3 derive_key("airbeam 2026 mesh v1 encryption", token)
```

TCP frames carry a u32 big-endian length prefix; UDP carries one frame per datagram (ping).
The envelope holds a random id, a timestamp, the sender and a `ClipSync`, `Notification`,
`Ping` or `Pong` message. Messages more than two minutes old, and repeats, are rejected, so
**keep clocks synchronised**. The replay cache is in memory, so a captured message can be
replayed within two minutes of a restart. There is no forward secrecy: a leaked token
exposes recorded traffic.

## Pairing token

A random 256-bit value in `~/.config/airbeam/pairing.key` (mode 0600, honouring
`XDG_CONFIG_HOME`). Treat it like a password.

## Development

```sh
CARGO_BUILD_JOBS=4 cargo test
CARGO_BUILD_JOBS=4 cargo clippy --all-targets
```

```
src/raop.rs      server and audio receiver; raop/ has RTSP, SDP, RTP, session, crypto
src/camera.rs    HTTPS/WebSocket/MJPEG bridge; assets/camera.html is the phone app
src/mesh.rs      encrypted protocol, clipboard watcher
src/mdns.rs      avahi publish and browse
src/pairing.rs   token storage
```

## License

MIT
