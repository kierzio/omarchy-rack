# prism-desk

Audio- and AI-reactive WGSL wallpapers for Wayland, with optional ambilight on
the Alienware AW-ELC (71 zones).

- Draws on the `wlr-layer-shell` background layer with `wgpu` (Vulkan), up to
  144 Hz per monitor. Clicks pass through.
- Reacts to audio level, stereo width and beats, GPU temperature and load, and
  local AI inference.
- Pauses for fullscreen windows and while `hyprlock` is running.
- Five built-in shaders, plus your own with hot reload.

Every hardware integration is optional. A missing source is ignored.

## Requirements

- A Wayland compositor with `wlr-layer-shell` (Hyprland, Sway, and others).
  GNOME does not provide it.
- A Vulkan driver.
- Rust 1.92 or newer (stable) and the `libwayland-client` library.
- Optional: Hyprland (`hyprctl`) for fullscreen detection, the NVIDIA driver for
  GPU telemetry, an [aurora](#audio-source) meter segment for audio, and an
  AW-ELC for LEDs.

## Install

```sh
CARGO_BUILD_JOBS=4 cargo build --release
install -Dm755 target/release/prism-desk ~/.local/bin/prism-desk
```

## Usage

```sh
prism-desk run                                   # nebula-pulse on every monitor
prism-desk run --shader cyber-grid --monitor DP-2
prism-desk run --fps 60 --render-scale 0.5       # lighter on the GPU
prism-desk run --ambilight                       # also drive the LEDs
prism-desk shaders                               # list shaders
prism-desk validate-shaders                      # type-check them with naga
prism-desk telemetry [--json]                    # live signals
prism-desk status [--json]                       # what was detected
prism-desk ambilight-test [--dry-run]            # LED sweep, or print packets
```

Stop `run` with Ctrl-C or `SIGTERM`. To start it with Hyprland:

```ini
exec-once = ~/.local/bin/prism-desk run
```

A desktop shell usually draws its own wallpaper on the same background layer.
`prism-desk` normally sits above it when started afterwards. If the shell
restarts and covers it, restart `prism-desk`.

## Shaders

| Name | Look |
|---|---|
| `nebula-pulse` | domain-warped gas clouds that bloom on the beat |
| `cyber-grid` | synthwave floor, striped sun, skyline equaliser |
| `audio-aurora` | polar curtains over a mountain ridge and lake |
| `thermal-wave` | topographic heat map driven by GPU temperature and load |
| `minimal-horizon` | quiet dusk gradient with one waveform |

### Writing your own

Put `name.wgsl` in `~/.config/prism-desk/shaders/` (or under
`$XDG_CONFIG_HOME`) and run `prism-desk run --shader name`. Saving the file
reloads it. If the new source is invalid, the previous version keeps running and
the error is logged. A file with a built-in's name overrides that built-in.

The quickest start is to copy a file from [`shaders/`](shaders/). A shader needs
`vs_main` and `fs_main`, three vertices are drawn with no vertex buffer, and the
only binding is:

```wgsl
struct Uniforms {
    resolution: vec2<f32>,  // pixels
    time: f32,              // seconds, wraps hourly
    audio_rms: f32,         // 0..1 over -48..0 dBFS
    audio_peak: f32,        // 0..1 over -48..0 dBFS
    stereo_width: f32,      // 1 - L/R correlation, clamped to 0..1
    beat: f32,              // 1 on a transient, then decays
    gpu_temp_norm: f32,     // 30..90 °C mapped to 0..1
    gpu_util: f32,          // 0..1
    ai_active: f32,         // 0 or 1
}
@group(0) @binding(0) var<uniform> u: Uniforms;
```

You may leave off trailing fields, but not reorder them. The surface is not
sRGB, so output values are display values.

Declare these constants to set the LED colours:

```wgsl
const PALETTE_LOW: vec3<f32> = vec3<f32>(0.1, 0.0, 0.3);
const PALETTE_MID: vec3<f32> = vec3<f32>(0.5, 0.1, 0.7);
const PALETTE_HIGH: vec3<f32> = vec3<f32>(0.1, 0.7, 0.9);
const PALETTE_BEAT: vec3<f32> = vec3<f32>(1.0, 0.4, 0.8);
```

## Behaviour

**Frame pacing.** Each monitor is capped at the lower of `--fps` and its refresh
rate. The cap drops to 60 when audio is silent and to 48 while AI is active.
Frames also wait for the compositor, so hidden surfaces are not drawn.

**Pausing.** A focused fullscreen window pauses every monitor. A fullscreen or
maximised window on a monitor's visible workspace pauses that monitor. This
includes fullscreen video.

**AI detection.** "Active" means an open TCP connection to port 8088 (llama.cpp,
Qwen) or 11434 (Ollama). A client that keeps an idle connection open also counts.
A server that is only listening does not.

### Audio source

Audio comes from the shared-memory meter block written by the
aurora DSP plugin (`aurora-omarchy`) at `/dev/shm/aurora-mon-<uid>`, mapped
read-only. It is a 72-byte `#[repr(C)]` struct, defined in `src/audio_shm.rs`
with an offset test. Without it, or when its callback counter stops, an idle
waveform is used. Set `PRISM_DESK_SHM=/name` to read another segment with the
same layout.

## Ambilight

The AW-ELC (`187c:0550`) is driven with `HIDIOCSFEATURE` reports: a 33-byte
report behind report-ID byte `0x00`, using the direct colour command `0x27` with
at most 25 zones per report. Zones 0-64 show a six-segment gradient and the last
six (logo and power ring) show the accent. Colours follow the shader palette and
beat, and shift toward red-orange as the GPU heats up.

The device is opened only by `run --ambilight` and `ambilight-test` (without
`--dry-run`). On exit the LEDs are set to the Omarchy theme accent.

If another lighting daemon (such as `aurora-glow`) is running, both write to the
same device. `prism-desk` re-sends its colours every three seconds, so expect a
brief flicker when the other daemon changes state. For clean output, stop that
daemon while using `--ambilight`.

Your user needs read and write access to the `hidraw` node. If it has none, add
a udev rule:

```
KERNEL=="hidraw*", ATTRS{idVendor}=="187c", ATTRS{idProduct}=="0550", TAG+="uaccess"
```

## Development

```sh
CARGO_BUILD_JOBS=4 cargo test
CARGO_BUILD_JOBS=4 cargo clippy --all-targets
```

One test renders every shader offscreen on the GPU and is skipped without
Vulkan. Set `PRISM_SNAPSHOT_DIR=/some/dir` to keep the frames as PPM images.
Tests never open `/dev/hidraw*`.

The renderer can be tried without touching your desktop in a headless Sway:

```sh
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway   # NVIDIA: add --unsupported-gpu
# then, with WAYLAND_DISPLAY set to the new socket:
prism-desk run
```

## Licence

MIT, see [LICENSE](LICENSE).
