# Contributing to Omarchy Rack

All 10 tools in this repository are MIT-licensed Rust instruments built for Arch Linux, Hyprland, and [Omarchy](https://omarchy.org).

## Structure

Each tool lives independently under `tools/<name>/` with its own `Cargo.toml`, `README.md`, and test suite so it can be built, tested, and installed without pulling unrelated dependencies.

```text
tools/
├── airbeam/         # AirPlay audio, phone webcam bridge, encrypted LAN clipboard mesh
├── ghost-display/   # Virtual Hyprland monitor + NVENC/JPEG stream + touch WebSocket PWA
├── hivemind/        # Heterogeneous LAN AI cluster orchestrator (CUDA + Metal via llama.cpp RPC)
├── kernel-warp/     # Custom Linux sched_ext eBPF scheduler for hybrid P/E-core CPUs
├── phantom/         # Sub-millisecond local voice-to-action desktop copilot
├── prism-desk/      # 144 Hz audio/AI-reactive WGSL Wayland wallpaper engine
├── sonar-room/      # PipeWire room correction & AutoEQ headphone convolver (LADSPA)
├── stemwire/        # Real-time 4-stem PipeWire audio separator & mixer (LADSPA + ONNX)
├── swarm-arena/     # Parallel git-worktree AI agent race & F1 pit-wall TUI
└── timewarp/        # Btrfs snapshot time machine & ephemeral copy-on-write sandboxes
```

## Running Tests

Test a single tool:

```sh
cd tools/timewarp
cargo test
cargo clippy --all-targets
```

Or test all tools on Linux:

```sh
make test
```

## Design Principles

- **Zero cloud lock-in:** Everything runs locally or on your trusted LAN.
- **Real-time safety where it counts:** Audio LADSPA `run()` paths allocate zero heap memory and never lock.
- **Explicit safety boundaries:** Tools never silently rewrite system configs, delete snapshots, or execute arbitrary shell commands from untrusted input.
- **Zero stubs:** Every binary compiles cleanly and ships with real tests.

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE) (`kernel-warp`'s eBPF C program is dual MIT/GPL as required by the Linux kernel).
