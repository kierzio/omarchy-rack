# ghost-display

Turn any phone, tablet or laptop with a browser into an extra monitor for
[Hyprland](https://hyprland.org). It is a small, open alternative to Apple
Sidecar: no app to install on the device, just scan a QR code.

```
ghost-display start --preset ipad-pro-11 --pos right
```

ghost-display creates a headless Hyprland output, streams it to a web page, and
sends touch, mouse and keyboard input back. The output is removed when you quit.

## Features

- **Real extra monitor**, with device presets and HiDPI scaling.
- **H.264** through NVIDIA NVENC (x264 as fallback), decoded with WebCodecs or
  Media Source Extensions, with a **JPEG** stream that works everywhere.
- **Flow control:** the device acknowledges frames, so a slow link lowers the
  frame rate instead of piling up delay. Static screens cost little.
- **Touch gestures, mouse, scroll and keyboard**, with no root and no daemon.
- **Token-protected** pairing by QR code.
- **Cleans up** on Ctrl+C, SIGTERM, closed terminal or panic. After `kill -9`,
  the next `start` or `stop` removes the leftover output.

## Requirements

| Needed | For |
|---|---|
| Hyprland (Lua or classic config) | the virtual monitor |
| `grim` | screen capture |
| `wtype` | keyboard input |
| `ffmpeg` | H.264 (optional; JPEG works without it) |
| `ydotool` | clicks, only if the Wayland virtual-pointer protocol is missing |

On Arch: `sudo pacman -S grim wtype ffmpeg`

## Install

```sh
cargo install --path . --root ~/.local   # installs ~/.local/bin/ghost-display
ghost-display probe                      # check GPU, encoders and tools
```

## Use

```sh
ghost-display start                                  # MacBook 14" on the right
ghost-display start --preset iphone-16-pro --pos left
ghost-display start --preset ipad-pro-13 --orientation portrait --pos above
ghost-display start --preset custom --width 1920 --height 1080
ghost-display status
ghost-display stop
```

Scan the QR code with a device on the same network. For a full-screen app feel,
use **Add to Home Screen**. The token changes on every start, so scan again
after a restart.

### Options for `start`

| Option | Default | Meaning |
|---|---|---|
| `--preset` | `macbook-14` | see `ghost-display presets` |
| `--width`, `--height` | from preset | logical size |
| `--scale` | from preset | Hyprland scale |
| `--fps` | 60 | refresh rate and stream cap |
| `--orientation` | preset's own | `portrait` or `landscape` |
| `--pos` | `right` | `right`, `left`, `below`, `above` |
| `--port` | 5920 | TCP port |
| `--bind` | `0.0.0.0` | listen address |
| `--quality` | 80 | JPEG quality |
| `--stream-scale` | 1.0 | stream below native resolution |
| `--no-h264` | off | JPEG only |
| `--no-auth` | off | no token (see Security) |

### Gestures

| On a touch screen | Does |
|---|---|
| Tap | left click |
| Drag | click and drag |
| Long press | right click |
| Two-finger drag | scroll |

The toolbar shows resolution, frame rate, network round trip and capture time,
and has buttons for codec, keyboard, fullscreen and reconnect. The keyboard
button also opens a row with Esc, Tab, modifiers and arrows.

## Firewall

If the page does not load and you run a firewall (Omarchy enables `ufw`):

```sh
sudo ufw allow 5920/tcp
```

## Security

Anyone with access can **see the virtual screen and type on your computer**.

- A random 128-bit token is required by default.
- Cross-site WebSocket requests are rejected.
- Traffic is **plain HTTP**, so someone able to sniff your network can read the
  token and the video. Use it on networks you trust, or tunnel it (for example
  over Tailscale or WireGuard).
- `--no-auth` lets anyone on the network take control. Avoid it.

Key presses go to whichever window has focus, which may be on another monitor.

## Performance

Measured on an RTX 4060 Ti at 2420x1668 (iPad Pro 11), on one machine over
loopback, with a mostly still desktop and a moving cursor:

| Stream | Frame rate | Bandwidth |
|---|---|---|
| H.264 (NVENC), Chrome | about 57 fps | about 1.5 Mbit/s |
| JPEG, raw client | about 50 fps | about 260 Mbit/s |

Video and moving content need more bandwidth than this. Over Wi-Fi prefer
H.264. For JPEG, lower `--quality`, or try `--stream-scale 0.75`. Values near
0.5 make `grim` resample very slowly.

## Troubleshooting

- **Hyprland set a different size:** run `hyprctl configerrors`, and check for a
  catch-all monitor rule that overrides new outputs.
- **The display jumped after editing your config:** a Hyprland reload drops the
  runtime monitor rule. Restart ghost-display.
- **A leftover `ghost-*` monitor:** `ghost-display stop`.

## How it works

| File | Role |
|---|---|
| `src/presets.rs` | presets and placement math |
| `src/hyprland.rs` | `hyprctl` IPC and the RAII output guard |
| `src/encoder.rs` | probing, `grim` capture, `ffmpeg` fragmented MP4 |
| `src/server.rs` | axum HTTP/WebSocket, pacing, flow control |
| `src/input.rs` | virtual pointer and `wtype` |
| `src/qr.rs` | token, URL, terminal QR |
| `src/cli.rs` | commands and lifecycle |
| `assets/index.html` | the whole web client, no dependencies |

`probe` also reports `av1_nvenc` and `hevc_nvenc`, but the stream uses H.264 for
the widest browser support. `wf-recorder` and `wl-screenrec` are reported but
not used.

## Development

```sh
CARGO_BUILD_JOBS=4 cargo test
CARGO_BUILD_JOBS=4 cargo build --release
```

Tests use a fake compositor and synthetic frames, so they never create monitors
or move your cursor. The ffmpeg tests need `ffmpeg` with `libx264`.

## Licence

MIT, see [LICENSE](LICENSE).
