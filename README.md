<p align="center">
  <img src="assets/hero-banner.svg" alt="Omarchy Rack — Ten pure-Rust instruments for Arch, Hyprland, PipeWire, and local AI" width="100%" />
</p>

<p align="center">
  <strong>Ten zero-cloud, pure-Rust instruments crafted for <a href="https://omarchy.org">Omarchy</a> (Arch Linux + Hyprland + PipeWire).</strong><br/>
  No Electron wrappers. No cloud lock-in. Real-time safe where it counts. 36,600+ lines of Rust, eBPF C, and WGSL.
</p>

<p align="center">
  <a href="https://kierzio.github.io/omarchy-rack/"><strong>Explore the Interactive Showcase &rarr;</strong></a>
  &nbsp;&middot;&nbsp;
  <a href="#the-10-instruments">Instruments</a>
  &nbsp;&middot;&nbsp;
  <a href="#system-topology">Architecture</a>
  &nbsp;&middot;&nbsp;
  <a href="#quick-start">Quick Start</a>
  &nbsp;&middot;&nbsp;
  <a href="LICENSE">MIT License</a>
</p>

---

## Why This Suite Exists

Modern Linux desktops — especially opinionated Arch + Hyprland setups like [Omarchy](https://omarchy.org) — deserve systems tooling built with the precision of dedicated studio hardware rather than fragile shell scripts or heavyweight web wrappers.

Every tool in **Omarchy Rack** is a standalone, self-contained Rust crate under [`tools/`](tools/) with its own `Cargo.toml`, real test suite (**321 unit & integration tests** across the rack), and explicit safety boundaries. Install one binary or build all ten.

---

## The 10 Instruments

### 01 · AI & Agents

| Instrument | What it does | Core Tech | Source |
| :--- | :--- | :--- | :---: |
| **[`swarm-arena`](tools/swarm-arena)** | Race AI coding agents (Claude, local Qwen, Ollama, Codex) concurrently in isolated git worktrees, grade with your real test command, and merge the winner from an F1 pit-wall TUI. | `git worktree` · `bubblewrap` · `ratatui` | 5,426 LOC · 27 tests |
| **[`hivemind`](tools/hivemind)** | Zero-config heterogeneous LAN AI cluster orchestrator uniting Linux NVIDIA CUDA machines and Apple Silicon Macs over `llama.cpp` RPC with automatic GGUF tensor-split planning. | GGUF parser · NVML · mDNS · OpenAI proxy | 3,818 LOC · 39 tests |
| **[`phantom`](tools/phantom)** | Sub-millisecond 100% local voice-to-action desktop copilot for Hyprland. Closed typed enum allowlist — zero shell execution, deterministic fast router with optional local LLM fallback. | Hyprland IPC · MPRIS · Superwhisper · JSON Schema | 3,521 LOC · 42 tests |

### 02 · Real-Time Audio & PipeWire DSP

| Instrument | What it does | Core Tech | Source |
| :--- | :--- | :--- | :---: |
| **[`stemwire`](tools/stemwire)** | Real-time 4-stem (**Vocals, Drums, Bass, Other**) PipeWire separator & terminal mixer via a zero-allocation LADSPA plugin, plus offline ONNX neural splitting (Demucs / MDX-Net). | STFT HPSS · LADSPA · `/dev/shm` · ONNX Runtime | 3,129 LOC · 20 tests |
| **[`sonar-room`](tools/sonar-room)** | Open-source PipeWire room correction & AutoEQ headphone calibration convolver. 16,384-tap zero-added-latency partitioned FFT FIR, Farina sine sweeps, and live crossfading daemon. | Partitioned FFT FIR · Farina Sweep · LADSPA | 4,294 LOC · 34 tests |

### 03 · Display, Wayland & Shaders

| Instrument | What it does | Core Tech | Source |
| :--- | :--- | :--- | :---: |
| **[`prism-desk`](tools/prism-desk)** | 144 Hz audio- and AI-reactive WGSL wallpaper engine on `wlr-layer-shell` (`wgpu` Vulkan) with 5 built-in shaders, live hot reload, fullscreen pause, and optional HID ambilight. | `wgpu` · Vulkan · `wlr-layer-shell` · WGSL | 3,663 LOC · 20 tests |
| **[`ghost-display`](tools/ghost-display)** | Open-source Sidecar for Hyprland. Spawns a virtual headless output, streams NVENC H.264 (or x264/JPEG) to any phone, tablet, or laptop browser over QR-paired WebSocket with touch input. | `hyprctl` · NVENC / FFmpeg · `axum` · WebCodecs PWA | 3,677 LOC · 33 tests |

### 04 · Kernel, Storage & Apple Continuity

| Instrument | What it does | Core Tech | Source |
| :--- | :--- | :--- | :---: |
| **[`kernel-warp`](tools/kernel-warp)** | Custom Linux `sched_ext` CO-RE eBPF scheduler for hybrid P/E-core CPUs. Pins audio & interactive tasks to P-cores with SMT sibling protection and moves builds/browsers to E-cores. *(Experimental)* | `sched_ext` · CO-RE eBPF C · `libbpf` · TUI | 3,086 LOC · 24 tests |
| **[`timewarp`](tools/timewarp)** | Try any command in an ephemeral Btrfs reflink + `bwrap` sandbox, inspect parallel BLAKE3 diffs, commit transactionally or vaporize — plus tagged snapshots, pacman ALPM hook, and timeline TUI. | Btrfs CoW · `bubblewrap` · BLAKE3 · `ratatui` | 4,102 LOC · 39 tests |
| **[`airbeam`](tools/airbeam)** | Apple-friendly LAN bridges in one binary: RAOP (AirPlay 1) PipeWire audio receiver, HTTPS phone webcam (`v4l2loopback` / MJPEG), and XChaCha20-Poly1305 encrypted clipboard & notification mesh. | RTSP/RAOP · XChaCha20-Poly1305 · BLAKE3 · mDNS | 4,144 LOC · 43 tests |

---

## System Topology

<p align="center">
  <img src="assets/architecture-map.svg" alt="Omarchy Rack System Stack Topology" width="100%" />
</p>

---

## Quick Start

### Selective Install (Recommended)

Each tool builds independently so you only pull the system libraries needed for the instruments you want:

```sh
git clone https://github.com/kierzio/omarchy-rack.git
cd omarchy-rack

# Inspect available tools
./install.sh list

# Build & install just the tools you want
./install.sh timewarp swarm-arena phantom

# Or build & install the full suite (Linux)
./install.sh all
```

Binaries install to `~/.local/bin` and PipeWire LADSPA plugins (`libstemwire_ladspa.so`, `libsonar_room_ladspa.so`) install to `~/.local/lib/ladspa`.

### Arch / Omarchy System Dependencies

| Tool | Arch Packages |
| :--- | :--- |
| All tools | `rust` (stable 1.92+), `git` |
| `prism-desk` | `wayland`, Vulkan driver |
| `ghost-display` | `grim`, `wtype`, `ffmpeg` (optional for H.264) |
| `stemwire` / `sonar-room` | `pipewire`, `pipewire-pulse`, `wireplumber` |
| `kernel-warp` | `clang`, `bpf`, `libbpf`, kernel with `CONFIG_SCHED_CLASS_EXT` & BTF |
| `timewarp` / `swarm-arena` | `bubblewrap`, `btrfs-progs` (for Btrfs snapshots) |
| `airbeam` | `avahi`, `wl-clipboard`, `libnotify`, `v4l2loopback-dkms` (optional) |
| `hivemind` | `llama.cpp` built with `-DGGML_RPC=ON`, `avahi` (optional) |

---

## Instrument Previews

<details>
<summary><strong><code>swarm-arena</code> — Race Claude, Qwen &amp; Codex in Parallel Worktrees</strong></summary>

```sh
swarm-arena race \
  --task "Add a --json flag to the status command" \
  --agents claude,qwen4 \
  --verify "cargo test"
```

```text
 SWARM-ARENA  PIT WALL  20261214-005741-9583  ⏱ 2.0s  2/2 in
┌ TIMING TOWER ──────────────────────────────────────────────────────┐
│POS DRIVER     STATE         TIME    VERIFY    DIFF        TOK  PTS │
│P1  claude     FINISHED      4.2s     PASS     +48 -6    1840  96.4 │
│P2  qwen4      FINISHED      6.1s     PASS     +61 -11   2110  89.2 │
└────────────────────────────────────────────────────────────────────┘
```
Full docs: [`tools/swarm-arena/README.md`](tools/swarm-arena/README.md)
</details>

<details>
<summary><strong><code>timewarp</code> — Disposable Copy-on-Write Sandboxes &amp; Btrfs Time Machine</strong></summary>

```sh
timewarp run --vaporize -- sh -c 'sed -i s/beta/BETA/ notes.txt; rm old.log; touch new.rs'
```

```text
timewarp: cloned /home/me/project (412 entries) in 14ms
timewarp: command exited 0; 1 added, 1 modified, 1 removed (-2.1 KiB net)
  A new.rs
  M notes.txt (content)
  D old.log
timewarp: vaporized sandbox; /home/me/project is untouched
```
Full docs: [`tools/timewarp/README.md`](tools/timewarp/README.md)
</details>

<details>
<summary><strong><code>phantom</code> — Sub-Millisecond Closed-Allowlist Voice Copilot</strong></summary>

```sh
phantom dry-run "dim the mackies, kill ollama, and pause the music"
```

```text
DRY RUN: 3 action(s) via fast router in 0.75 ms
  1. [plan] send `dim on` to /run/user/1000/aurora-mon.sock (fallback: monctl)
  2. [plan] run: aurora-ai stop
  3. [plan] media: pause (playerctl, else MPRIS over busctl)
```
Full docs: [`tools/phantom/README.md`](tools/phantom/README.md)
</details>

<details>
<summary><strong><code>stemwire</code> &amp; <code>sonar-room</code> — Zero-Alloc Real-Time PipeWire DSP</strong></summary>

```sh
# Real-time 4-stem mixer inside PipeWire
stemwire install-pipewire
stemwire tui

# Zero-added-latency 16,384-tap partitioned FFT room/headphone correction
sonar-room install-pipewire
sonar-room profile set sennheiser-hd280pro
sonar-room curve sennheiser-hd280pro
```
Full docs: [`tools/stemwire/README.md`](tools/stemwire/README.md) · [`tools/sonar-room/README.md`](tools/sonar-room/README.md)
</details>

<details>
<summary><strong><code>prism-desk</code> &amp; <code>ghost-display</code> — 144 Hz WGSL Shaders &amp; Hyprland Sidecar</strong></summary>

```sh
# 144 Hz audio/AI-reactive Wayland background layer
prism-desk run --shader audio-aurora --monitor DP-2

# Turn an iPad or phone browser into a second Hyprland monitor via QR
ghost-display start --preset ipad-pro-11 --pos right
```
Full docs: [`tools/prism-desk/README.md`](tools/prism-desk/README.md) · [`tools/ghost-display/README.md`](tools/ghost-display/README.md)
</details>

<details>
<summary><strong><code>hivemind</code>, <code>kernel-warp</code> &amp; <code>airbeam</code> — LAN Cluster, eBPF Scheduler &amp; Apple Bridge</strong></summary>

```sh
# Pool Linux CUDA + Mac Metal into one llama.cpp model
hivemind serve --model /path/to/model.gguf

# Inspect hybrid P/E-core topology and verify CO-RE eBPF scheduler
kernel-warp topology
sudo kernel-warp verify

# Start AirPlay receiver + HTTPS webcam bridge + XChaCha20 clipboard mesh
airbeam up
```
Full docs: [`tools/hivemind/README.md`](tools/hivemind/README.md) · [`tools/kernel-warp/README.md`](tools/kernel-warp/README.md) · [`tools/airbeam/README.md`](tools/airbeam/README.md)
</details>

---

## Engineering Guarantees

- **Zero heap allocations on real-time audio threads:** Both `stemwire` and `sonar-room` enforce zero-alloc `run()` callbacks via custom counting-allocator tests and communicate with PipeWire over lock-free `/dev/shm` blocks.
- **No arbitrary shell execution from speech or LLMs:** `phantom` routes strictly into one closed Rust enum (`PhantomAction`), validates bounds, and rejects negated or partially-understood utterances.
- **Non-destructive by default:** `timewarp` never deletes snapshots or performs rollbacks automatically (it prints audited commands), and `ghost-display` cleans up virtual Hyprland outputs via RAII guards.
- **Honest status notes:** `kernel-warp` passes the Linux 7.3 kernel verifier and loader tests up to attach, and is marked experimental until tuned on your target kernel; `airbeam` implements classic RAOP (AirPlay 1) without bundling third-party RSA keys. Read each tool's `README.md` before deploying in production.

---

## GitHub Pages Showcase

The interactive showcase website lives in [`docs/`](docs/) (zero build step, pure static HTML/CSS/Canvas/JS, ready for GitHub Pages directly from `main` / `/docs` or via [`.github/workflows/pages.yml`](.github/workflows/pages.yml)).

Preview it locally:

```sh
make docs-serve
# open http://localhost:4173
```

---

## License & Attributions

Released under the **[MIT License](LICENSE)** — Copyright &copy; 2026 Kieran Hartley.

- [`tools/kernel-warp/bpf/kernel_warp.bpf.c`](tools/kernel-warp/bpf/kernel_warp.bpf.c) is dual-licensed **MIT / GPL-2.0** as required for Linux eBPF kernel programs.
- Two built-in headphone profiles in [`tools/sonar-room/profiles/`](tools/sonar-room/profiles/) incorporate [AutoEq](https://github.com/jaakkopasanen/AutoEq) measurements under its MIT license ([`LICENSE-AutoEq`](tools/sonar-room/profiles/LICENSE-AutoEq)).
- Not affiliated with Apple, Sonarworks, or Omarchy.
