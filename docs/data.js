// Verified metadata for all 10 Omarchy Rack instruments
// Counts and specs extracted directly from tools/<name>/ source trees.

window.OMARCHY_DATA = {
  repoUrl: "https://github.com/kierzio/omarchy-rack",
  domains: [
    { id: "all", label: "All 10", accent: "#22D3EE" },
    { id: "ai", label: "AI & Agents", accent: "#22D3EE" },
    { id: "audio", label: "Audio & DSP", accent: "#F59E0B" },
    { id: "display", label: "Display & Shaders", accent: "#A78BFA" },
    { id: "system", label: "Kernel & Continuity", accent: "#34D399" }
  ],
  tools: [
    {
      id: "prism-desk",
      num: "01",
      name: "prism-desk",
      domain: "display",
      domainLabel: "Display & Shaders",
      accent: "#A78BFA",
      tagline: "144 Hz audio- and AI-reactive WGSL wallpaper engine on Wayland.",
      summary:
        "Draws GPU shaders directly onto the wlr-layer-shell background layer via wgpu (Vulkan) at up to 144 Hz per monitor. Reacts to live audio RMS, stereo width, beat transients, GPU thermals, and active local AI inference, pausing automatically for fullscreen windows and hyprlock.",
      rustLoc: 2874,
      otherLoc: 789,
      tests: 20,
      status: "stable",
      binary: "prism-desk",
      quickCmd: "prism-desk run --shader audio-aurora --monitor DP-2",
      archDeps: ["wayland"],
      tags: ["wgpu / Vulkan", "wlr-layer-shell", "5 WGSL Shaders", "Hot Reload"],
      metrics: [
        { k: "Refresh", v: "Up to 144 Hz" },
        { k: "Built-in Shaders", v: "5 WGSL" },
        { k: "Tests", v: "20 passing" }
      ],
      commands: [
        { cmd: "prism-desk run", desc: "Start nebula-pulse across every Wayland monitor" },
        { cmd: "prism-desk run --shader cyber-grid --fps 60 --render-scale 0.5", desc: "Lower GPU footprint on secondary displays" },
        { cmd: "prism-desk validate-shaders", desc: "Type-check built-in and custom WGSL shaders via naga" },
        { cmd: "prism-desk telemetry --json", desc: "Inspect live audio, GPU temp, and AI signals" }
      ],
      architecture: [
        "Renders 3-vertex fullscreen triangles via wgpu Vulkan with zero vertex buffer overhead.",
        "Smart frame pacing drops to 60 fps during silence and 48 fps while local LLMs run on ports 8088/11434.",
        "Custom shaders in ~/.config/prism-desk/shaders/ hot-reload safely without dropping the previous valid pipeline."
      ],
      safety: "Every hardware source is optional. Fullscreen windows and hyprlock automatically pause rendering."
    },
    {
      id: "ghost-display",
      num: "02",
      name: "ghost-display",
      domain: "display",
      domainLabel: "Display & Shaders",
      accent: "#A78BFA",
      tagline: "Open-source Apple Sidecar for Hyprland — zero client app required.",
      summary:
        "Creates a real headless Hyprland output with HiDPI presets (iPad Pro, iPhone, MacBook), streams H.264 via NVENC (or x264/JPEG fallback) over WebSocket to any browser, and sends multitouch gestures, mouse, and keyboard input back with QR token pairing.",
      rustLoc: 3193,
      otherLoc: 484,
      tests: 33,
      status: "stable",
      binary: "ghost-display",
      quickCmd: "ghost-display start --preset ipad-pro-11 --pos right",
      archDeps: ["grim", "wtype", "ffmpeg"],
      tags: ["Hyprland Headless", "NVENC H.264", "WebCodecs PWA", "QR Pairing"],
      metrics: [
        { k: "NVENC Stream", v: "~57 fps / 1.5 Mbps" },
        { k: "Auth", v: "128-bit QR Token" },
        { k: "Tests", v: "33 passing" }
      ],
      commands: [
        { cmd: "ghost-display start --preset ipad-pro-11 --pos right", desc: "Spawn virtual monitor and print pairing QR code" },
        { cmd: "ghost-display start --preset custom --width 1920 --height 1080", desc: "Create custom resolution headless display" },
        { cmd: "ghost-display probe", desc: "Detect GPU encoders (NVENC/x264) and capture binaries" },
        { cmd: "ghost-display stop", desc: "Tear down active or leftover ghost-* outputs" }
      ],
      architecture: [
        "RAII Hyprland output guard cleans up virtual displays on Ctrl-C, SIGTERM, terminal close, or panic.",
        "Frame-ACK flow control adapts stream rate to Wi-Fi throughput instead of building latency queues.",
        "Entire touch client ships in a single dependency-free HTML PWA supporting tap, drag, long-press, and 2-finger scroll."
      ],
      safety: "Random 128-bit per-session token required by default; cross-site WebSocket origins rejected. Use on trusted LAN or Tailscale/WireGuard."
    },
    {
      id: "stemwire",
      num: "03",
      name: "stemwire",
      domain: "audio",
      domainLabel: "Audio & DSP",
      accent: "#F59E0B",
      tagline: "Real-time 4-stem PipeWire separator & mixer (Vocals, Drums, Bass, Other).",
      summary:
        "Splits live system audio inside PipeWire's filter-chain into four independent faders using STFT harmonic/percussive separation and zero-phase Linkwitz-Riley filtering — plus offline ONNX neural splitting (Demucs / MDX-Net) for studio-grade WAV exports.",
      rustLoc: 3059,
      otherLoc: 70,
      tests: 20,
      status: "stable",
      binary: "stemwire + libstemwire_ladspa.so",
      quickCmd: "stemwire install-pipewire && stemwire tui",
      archDeps: ["pipewire", "pipewire-pulse", "wireplumber"],
      tags: ["PipeWire LADSPA", "0-Alloc RT Path", "STFT HPSS", "ONNX Demucs"],
      metrics: [
        { k: "Frame Compute", v: "0.2 ms / 10.7 ms hop" },
        { k: "RT Allocs", v: "0 (tested)" },
        { k: "Tests", v: "20 passing" }
      ],
      commands: [
        { cmd: "stemwire install-pipewire --dry-run", desc: "Preview the isolated PipeWire drop-in config" },
        { cmd: "stemwire tui", desc: "Open live 4-fader terminal mixer with meters & presets" },
        { cmd: "stemwire preset karaoke", desc: "Switch preset (flat, karaoke, drums-only, bass-isolate, acapella)" },
        { cmd: "stemwire split song.wav --out stems/", desc: "Offline 32-bit float WAV splitting (DSP or ONNX model)" }
      ],
      architecture: [
        "Four spectral masks sum strictly to unity: with all faders at 0 dB, output reconstructs input within 1e-4.",
        "Lock-free /dev/shm control block lets CLI and TUI adjust faders live while audio plays.",
        "C ABI counting-allocator test guarantees zero heap allocations, locks, or syscalls inside LADSPA run()."
      ],
      safety: "Writes only its own drop-in file (refuses to overwrite foreign configs) and leaves your default sink untouched."
    },
    {
      id: "sonar-room",
      num: "04",
      name: "sonar-room",
      domain: "audio",
      domainLabel: "Audio & DSP",
      accent: "#F59E0B",
      tagline: "Zero-added-latency PipeWire room & AutoEQ headphone convolver.",
      summary:
        "Open-source acoustic calibration inside PipeWire. Convolves up to 16,384 minimum-phase FIR taps per channel with zero added latency, measures rooms via Farina exponential sine sweeps, imports AutoEQ ParametricEQ profiles, and auto-switches filters per output device.",
      rustLoc: 4294,
      otherLoc: 0,
      tests: 34,
      status: "stable",
      binary: "sonar-room + libsonar_room_ladspa.so",
      quickCmd: "sonar-room profile set sennheiser-hd280pro && sonar-room curve sennheiser-hd280pro",
      archDeps: ["pipewire", "pipewire-pulse", "wireplumber"],
      tags: ["16,384-Tap FIR", "Zero Added Latency", "Farina Sweep", "AutoEQ"],
      metrics: [
        { k: "Convolver", v: "128 Direct + FFT" },
        { k: "Boost Ceiling", v: "+6.0 dB max" },
        { k: "Tests", v: "34 passing" }
      ],
      commands: [
        { cmd: "sonar-room install-pipewire", desc: "Install nofail PipeWire filter-chain correction sink" },
        { cmd: "sonar-room import-autoeq ParametricEQ.txt --name hd650", desc: "Import any AutoEQ measurement profile" },
        { cmd: "sonar-room measure --name desk --input <mic> --f-max 500 --apply", desc: "Run Farina sine sweep and synthesize room correction" },
        { cmd: "sonar-room daemon", desc: "Event-driven pactl subscribe daemon for automatic profile switching" }
      ],
      architecture: [
        "Hybrid direct-FIR (first 128 taps) + uniform partitioned overlap-save FFT delivers zero extra latency.",
        "Double-buffered /dev/shm filter slots with sequence counters crossfade smoothly on profile changes with no PipeWire restart.",
        "Folded real cepstrum enforces minimum-phase filters and strict +6 dB boost caps above speaker roll-off."
      ],
      safety: "PipeWire module is marked nofail so audio boot never breaks. Built-in estimates are explicitly labelled vs AutoEq measurements."
    },
    {
      id: "swarm-arena",
      num: "05",
      name: "swarm-arena",
      domain: "ai",
      domainLabel: "AI & Agents",
      accent: "#22D3EE",
      tagline: "Multi-agent AI code-off & F1 pit-wall orchestrator in parallel git worktrees.",
      summary:
        "Races Claude Code, local Qwen (llama.cpp), Ollama, and custom CLI agents concurrently on the same coding task, each in an isolated git worktree. Grades every submission with your real test command, displays an F1 timing tower TUI, and merges the winner cleanly.",
      rustLoc: 5426,
      otherLoc: 0,
      tests: 27,
      status: "stable",
      binary: "swarm-arena",
      quickCmd: 'swarm-arena race --task "Add --json flag" --agents claude,qwen4 --verify "cargo test"',
      archDeps: ["git", "bubblewrap"],
      tags: ["Git Worktrees", "F1 Pit-Wall TUI", "Bubblewrap", "Multi-Agent"],
      metrics: [
        { k: "Scoring", v: "0–100 (Test-First)" },
        { k: "Isolation", v: "Worktree + bwrap" },
        { k: "Tests", v: "27 passing" }
      ],
      commands: [
        { cmd: 'swarm-arena race --task "..." --agents claude,qwen4 --verify "cargo test"', desc: "Launch concurrent race and open F1 pit-wall TUI" },
        { cmd: "swarm-arena pick latest claude --apply", desc: "Merge a specific run winner (--no-ff) into current branch" },
        { cmd: "swarm-arena bench --spec suite.toml", desc: "Run multi-round benchmark suites and export JSON reports" },
        { cmd: "swarm-arena clean", desc: "Remove arena worktrees, temporary branches, and cache state" }
      ],
      architecture: [
        "Stages and commits agent changes before running --verify so build artifacts never pollute diffs.",
        "Parses pass/fail test counts from cargo, pytest, jest, vitest, and go test -v; failing runs can never outrank passing ones.",
        "HTTP model agents run file tools strictly confined to their worktree and shell commands inside networkless bubblewrap."
      ],
      safety: "Nothing touches your working branch until you inspect diffs and press Enter (or run pick). Warns if main tree mutates mid-race."
    },
    {
      id: "hivemind",
      num: "06",
      name: "hivemind",
      domain: "ai",
      domainLabel: "AI & Agents",
      accent: "#22D3EE",
      tagline: "Zero-config heterogeneous LAN AI cluster (Linux CUDA + macOS Metal).",
      summary:
        "Pools GPUs across your local network to run large llama.cpp GGUF models across NVIDIA Linux boxes and Apple Silicon Macs. Automatically discovers peers, reads GGUF tensor headers, computes optimal VRAM/MoE layer splits, supervises llama-server, and serves an OpenAI-compatible API.",
      rustLoc: 3818,
      otherLoc: 0,
      tests: 39,
      status: "stable",
      binary: "hivemind",
      quickCmd: "hivemind serve --model /path/to/model.gguf",
      archDeps: ["avahi"],
      tags: ["llama.cpp RPC", "CUDA + Metal", "GGUF Planner", "OpenAI API"],
      metrics: [
        { k: "Discovery", v: "UDP + mDNS" },
        { k: "Failover", v: "Auto Re-Plan" },
        { k: "Tests", v: "39 passing" }
      ],
      commands: [
        { cmd: "hivemind status", desc: "Inspect local GPUs, llama.cpp RPC support, and LAN peers" },
        { cmd: "hivemind plan --model model.gguf --ctx 32768", desc: "Compute exact --tensor-split and MoE offload flags" },
        { cmd: "hivemind worker", desc: "Advertise a Linux box as an rpc-server node" },
        { cmd: "hivemind init-mac > init-mac.sh", desc: "Generate a one-shot Apple Silicon Metal worker bootstrapper" }
      ],
      architecture: [
        "Reads GGUF shard headers directly to separate routed MoE experts, PLE engrams, and attention KV caches.",
        "Automatically offloads PLE engram tables via mmap while keeping hot attention layers on GPU VRAM.",
        "Supervises llama-server and replans seamlessly if a sleeping laptop or peer drops off the network."
      ],
      safety: "Loopback-only HTTP proxy with Host-header validation; ignores public IPs and supports strict allowed_peers allowlists."
    },
    {
      id: "phantom",
      num: "07",
      name: "phantom",
      domain: "ai",
      domainLabel: "AI & Agents",
      accent: "#22D3EE",
      tagline: "Sub-millisecond 100% local voice-to-action desktop copilot for Hyprland.",
      summary:
        "Turns spoken multi-clause commands into strictly typed desktop actions in under 1 ms using a deterministic parser (with optional local OpenAI-compatible LLM fallback). Controls Hyprland windows, workspaces, media players, audio, and GPU modes without ever invoking a shell.",
      rustLoc: 3521,
      otherLoc: 0,
      tests: 42,
      status: "stable",
      binary: "phantom",
      quickCmd: 'phantom dry-run "dim the mackies, kill ollama, and pause the music"',
      archDeps: ["playerctl", "libnotify"],
      tags: ["<1ms Router", "Closed Enum", "Zero Shell", "Hyprland IPC"],
      metrics: [
        { k: "Fast Router", v: "~0.75 ms" },
        { k: "Shell Exec", v: "0 (Blocked)" },
        { k: "Tests", v: "42 passing" }
      ],
      commands: [
        { cmd: 'phantom dry-run "move firefox to portrait and pause spotify"', desc: "Inspect parsed typed actions without executing" },
        { cmd: "phantom listen", desc: "Capture one utterance via Superwhisper and run it" },
        { cmd: "phantom daemon --dictation", desc: "Listen continuously for wake-word voice triggers" },
        { cmd: "phantom tools --json", desc: "Export JSON Schema for the closed PhantomAction enum" }
      ],
      architecture: [
        "Single closed Rust enum (PhantomAction) rejects unknown tools, extra fields, and out-of-range values.",
        "All-or-nothing clause execution: one unrecognised or negated clause ('don't mute') rejects the entire utterance.",
        "Optional --llm fallback enforces loopback-only endpoints unless PHANTOM_ALLOW_REMOTE_LLM=1 is explicitly set."
      ],
      safety: "No generic 'run command' tool exists. Restricted character sets prevent spoken text from ever reaching Hyprland's Lua evaluator."
    },
    {
      id: "kernel-warp",
      num: "08",
      name: "kernel-warp",
      domain: "system",
      domainLabel: "Kernel & Continuity",
      accent: "#34D399",
      tagline: "Custom Linux sched_ext CO-RE eBPF scheduler for hybrid P/E-core CPUs.",
      summary:
        "Written in CO-RE eBPF C with a Rust + libbpf front end. Pins audio and interactive desktop tasks onto Performance cores with SMT sibling protection, routes compilers and browsers to Efficiency cores with idle P-core overflow, and streams per-CPU wake-to-run latency histograms.",
      rustLoc: 2383,
      otherLoc: 703,
      tests: 24,
      status: "experimental",
      binary: "kernel-warp + kernel_warp.bpf.o",
      quickCmd: "kernel-warp topology && sudo kernel-warp verify",
      archDeps: ["clang", "bpf", "libbpf"],
      tags: ["sched_ext", "CO-RE eBPF C", "Hybrid P/E Cores", "SMT Guard"],
      metrics: [
        { k: "Queues", v: "3 DSQ Tiers" },
        { k: "Profiles", v: "studio / game / bal" },
        { k: "Tests", v: "24 passing" }
      ],
      commands: [
        { cmd: "kernel-warp topology --json", desc: "Detect P-cores, E-cores, and SMT sibling pairs from sysfs" },
        { cmd: "sudo kernel-warp verify", desc: "Run static + Linux kernel BPF verifier checks without attaching" },
        { cmd: "sudo kernel-warp run --profile studio", desc: "Attach scheduler with 3ms audio slice & SMT protection" },
        { cmd: "kernel-warp top", desc: "Live TUI dashboard of dispatch stats and log2 latency buckets" }
      ],
      architecture: [
        "Three dispatch queues: DSQ 0 AUDIO_RT (FIFO), DSQ 1 INTERACTIVE (weighted vtime), DSQ 2 BACKGROUND (weighted vtime).",
        "Work-conserving starvation guards ensure background work never stalls beyond the profile threshold (30–60 ms).",
        "build.rs generates vmlinux.h directly from /sys/kernel/btf/vmlinux and embeds the compiled BPF object."
      ],
      safety: "Experimental: passes Linux 7.3 verifier and loader tests up to attach. bpf_link auto-detaches on exit, 5s kernel watchdog, or SysRq-S."
    },
    {
      id: "timewarp",
      num: "09",
      name: "timewarp",
      domain: "system",
      domainLabel: "Kernel & Continuity",
      accent: "#34D399",
      tagline: "Btrfs snapshot time machine & ephemeral copy-on-write sandboxes.",
      summary:
        "Try risky commands without consequences: timewarp run reflinks a directory in milliseconds, runs your command inside bubblewrap, shows a parallel BLAKE3 diff of every change, and lets you commit transactionally or vaporize. Also manages tagged read-only Btrfs snapshots and pacman hooks.",
      rustLoc: 4102,
      otherLoc: 0,
      tests: 39,
      status: "stable",
      binary: "timewarp",
      quickCmd: "timewarp run --vaporize -- make install",
      archDeps: ["btrfs-progs", "bubblewrap"],
      tags: ["Btrfs Reflink", "Parallel BLAKE3", "bwrap Sandbox", "ALPM Hook"],
      metrics: [
        { k: "Clone Speed", v: "~14 ms (CoW)" },
        { k: "Diff Hash", v: "Parallel BLAKE3" },
        { k: "Tests", v: "39 passing" }
      ],
      commands: [
        { cmd: "timewarp run -- cargo update", desc: "Clone dir, run command in bwrap, review diff, commit or discard" },
        { cmd: "timewarp diff /.snapshots/1/snapshot / --content", desc: "Parallel BLAKE3 + unified line diff across trees" },
        { cmd: "sudo timewarp snap before-upgrade", desc: "Create tagged read-only Btrfs snapshot" },
        { cmd: "timewarp ui", desc: "Interactive ratatui snapshot timeline & line-diff browser" }
      ],
      architecture: [
        "Transactional commit checks for live conflicts first, journals operations for automatic rollback, and atomically renames files.",
        "Generates a root-safe pacman pre-transaction ALPM hook that checks free space before upgrades.",
        "Works even on non-Btrfs filesystems by falling back to clean directory copies."
      ],
      safety: "Never deletes snapshots or executes rollbacks automatically — prints exact audited commands. Sandbox is a safety net, not a hostile-code VM."
    },
    {
      id: "airbeam",
      num: "10",
      name: "airbeam",
      domain: "system",
      domainLabel: "Kernel & Continuity",
      accent: "#34D399",
      tagline: "Apple-friendly LAN bridges for Linux: AirPlay audio, phone webcam & encrypted mesh.",
      summary:
        "One Rust binary uniting three cross-device LAN bridges: an RAOP (AirPlay 1) audio receiver feeding PipeWire, an HTTPS phone/Mac browser webcam bridge (with v4l2loopback + MJPEG), and an XChaCha20-Poly1305 encrypted clipboard & notification mesh over mDNS.",
      rustLoc: 3940,
      otherLoc: 204,
      tests: 43,
      status: "stable",
      binary: "airbeam",
      quickCmd: "airbeam up",
      archDeps: ["avahi", "wl-clipboard", "libnotify", "ffmpeg"],
      tags: ["RAOP AirPlay", "HTTPS Webcam", "XChaCha20-Poly1305", "mDNS Mesh"],
      metrics: [
        { k: "Mesh Cipher", v: "XChaCha20-Poly1305" },
        { k: "Key Derivation", v: "BLAKE3 256-bit" },
        { k: "Tests", v: "43 passing" }
      ],
      commands: [
        { cmd: "airbeam up", desc: "Launch AirPlay receiver, phone webcam bridge, and clipboard mesh" },
        { cmd: "airbeam airplay --name Omarchy --et 0", desc: "Start unencrypted RAOP L16/ALAC PipeWire audio receiver" },
        { cmd: "airbeam camera --v4l2 /dev/video10", desc: "QR-paired HTTPS phone webcam fed into v4l2loopback" },
        { cmd: "airbeam pair --print && airbeam mesh", desc: "Pair Linux/macOS devices for encrypted clipboard + notifications" }
      ],
      architecture: [
        "Mesh frames use ABM1 header + 24-byte nonce + XChaCha20-Poly1305 with BLAKE3-derived key and 2-minute replay window.",
        "Skips Linux clipboard entries marked secret by password managers automatically.",
        "Phone camera bridge serves a self-contained HTTPS PWA with QR token pairing and zero external JS dependencies."
      ],
      safety: "Implements classic RAOP (AirPlay 1) without bundling third-party Apple RSA keys. Pairing key stored mode 0600."
    }
  ],

  // Real ParametricEQ filters loaded directly from tools/sonar-room/profiles/*.txt
  sonarProfiles: {
    "sennheiser-hd280pro": {
      name: "Sennheiser HD 280 Pro",
      source: "oratory1990 measurement via AutoEq (MIT)",
      preamp: -5.8,
      filters: [
        { type: "LSC", fc: 105, gain: -4.2, q: 0.70 },
        { type: "PK", fc: 475, gain: -2.1, q: 0.42 },
        { type: "PK", fc: 3946, gain: 5.9, q: 1.82 },
        { type: "PK", fc: 77, gain: 4.7, q: 2.17 },
        { type: "PK", fc: 41, gain: -3.0, q: 1.35 },
        { type: "HSC", fc: 10000, gain: 3.0, q: 0.70 },
        { type: "PK", fc: 126, gain: -3.7, q: 3.71 },
        { type: "PK", fc: 178, gain: 2.3, q: 3.81 },
        { type: "PK", fc: 101, gain: 2.7, q: 6.00 },
        { type: "PK", fc: 7834, gain: 1.1, q: 3.95 }
      ]
    },
    "sennheiser-hd458bt": {
      name: "Sennheiser HD 458BT (Proxy)",
      source: "Proxy: oratory1990 HD 450BT via AutoEq (MIT)",
      preamp: -6.4,
      filters: [
        { type: "LSC", fc: 105, gain: -2.7, q: 0.70 },
        { type: "PK", fc: 2417, gain: -4.2, q: 0.56 },
        { type: "PK", fc: 3855, gain: 8.3, q: 1.65 },
        { type: "PK", fc: 151, gain: -3.0, q: 1.14 },
        { type: "PK", fc: 6571, gain: 3.5, q: 1.15 },
        { type: "HSC", fc: 10000, gain: 5.6, q: 0.70 },
        { type: "PK", fc: 8215, gain: -2.8, q: 4.27 },
        { type: "PK", fc: 374, gain: 0.9, q: 2.79 },
        { type: "PK", fc: 656, gain: -0.6, q: 2.31 },
        { type: "PK", fc: 41, gain: -0.2, q: 1.75 }
      ]
    },
    "mackie-cr3": {
      name: "Mackie CR3 Monitors",
      source: "Hand-tuned estimate (tames mid-bass hump & bright treble)",
      preamp: -2.0,
      filters: [
        { type: "PK", fc: 110, gain: -3.5, q: 1.40 },
        { type: "PK", fc: 250, gain: -1.0, q: 1.20 },
        { type: "PK", fc: 1200, gain: 2.0, q: 0.70 },
        { type: "HSC", fc: 8000, gain: -2.5, q: 0.70 }
      ]
    },
    "austrian-audio-hix25bt": {
      name: "Austrian Audio Hi-X25BT",
      source: "Hand-tuned estimate (gentle low-mid trim & air lift)",
      preamp: -1.5,
      filters: [
        { type: "LSC", fc: 105, gain: -1.0, q: 0.70 },
        { type: "PK", fc: 700, gain: -1.5, q: 0.80 },
        { type: "HSC", fc: 9000, gain: 1.5, q: 0.70 }
      ]
    },
    "airpods-pro-3": {
      name: "AirPods Pro 3",
      source: "Hand-tuned estimate (softens V-shaped tuning)",
      preamp: -1.0,
      filters: [
        { type: "LSC", fc: 90, gain: -3.0, q: 0.70 },
        { type: "PK", fc: 1200, gain: 1.0, q: 0.80 },
        { type: "PK", fc: 5500, gain: -1.5, q: 1.20 },
        { type: "HSC", fc: 9000, gain: -2.0, q: 0.70 }
      ]
    },
    "flat": {
      name: "Flat (Identity)",
      source: "Zero-latency pass-through reference",
      preamp: 0.0,
      filters: []
    }
  }
};
