# kernel-warp

A hybrid-CPU aware Linux scheduler built on `sched_ext`, written as a CO-RE BPF
program with a Rust + libbpf front end.

It keeps audio and interactive work on performance cores, moves compilers,
browsers and batch jobs to efficiency cores, and overflows onto idle P-cores so
that cores do not sit unused.

> **Status: experimental.** Every program passes the kernel verifier on Linux
> 7.3.6 and the loader is tested up to (but not including) attach. The scheduler
> has **not yet been run attached**, so there are no latency or throughput
> measurements. Expect to tune it.

## Requirements

- Linux with `CONFIG_SCHED_CLASS_EXT` and `CONFIG_DEBUG_INFO_BTF`
  (developed against 7.3; the build checks for the kfuncs it needs)
- clang, bpftool, libbpf 1.4 or newer with headers, stable Rust 1.85 or newer
- root for `run` and for the verifier stage of `verify`

On Arch: `pacman -S rust clang bpf libbpf`.

## Build and install

```sh
CARGO_BUILD_JOBS=4 cargo test
./install.sh          # ~/.local/bin and ~/.local/share/kernel-warp
```

`build.rs` generates `vmlinux.h` from `/sys/kernel/btf/vmlinux`, so build on
(or for the BTF of) the kernel you will run. `KERNEL_WARP_BTF`, `CLANG` and
`BPFTOOL` override the defaults. The BPF object is embedded in the binary; the
installed `.bpf.o` is a copy for inspection (`verify --object`).

## Usage

```sh
kernel-warp topology [--json]     # detected P/E cores and SMT pairs
kernel-warp status [--json]       # sched_ext state, load, latency
kernel-warp verify                # static checks, no privileges
sudo kernel-warp verify           # plus the kernel verifier; never attaches
sudo kernel-warp run --profile studio|game|balanced
kernel-warp top                   # live dashboard (sudo for latency stats)
```

`sudo` usually does not search `~/.local/bin`; use
`sudo ~/.local/bin/kernel-warp ...`.

### Running it

`run` refuses to start while another sched_ext scheduler (scx_lavd, scx_bpfland,
`scx_loader`, ...) is active. Stop that one yourself first, then run. Stop
kernel-warp with Ctrl-C or SIGTERM.

You can always get back to the default scheduler:

- the registration is a `bpf_link`, so it is removed if the process dies;
- the kernel ejects a scheduler that leaves a runnable task waiting for 5 s;
- SysRq-S disables any sched_ext scheduler.

CPU hotplug also ejects it (the topology is fixed at load); just start it again.

### Classifying processes

Tasks are matched by `comm` (thread name, then process name), which the kernel
truncates to 15 characters.

```sh
sudo kernel-warp run --profile studio --class mpv=audio --class blender=background
```

| Class | Built-in examples | Placement |
|---|---|---|
| `audio` | pipewire, wireplumber, jackd, ardour, reaper | P-cores, preempts others |
| `interactive` | Hyprland, gamescope, steam, `*.exe`, anything unknown | P-cores |
| `background` | cargo, rustc, clang, make, firefox, chromium, niced tasks | E-cores, idle P overflow |

The full lists are in `src/cli.rs`.

Threads using `SCHED_FIFO`/`SCHED_RR` (PipeWire's and JACK's realtime threads,
when rtkit or limits grant it) stay in the kernel's RT class, which already runs
ahead of sched_ext. kernel-warp covers their non-realtime threads.

## Design

```
            wakeup
              |
        select_cpu: idle CPU in the class's domain? --> run at once
              | no
        enqueue ----> DSQ 0 AUDIO_RT      (FIFO)
                      DSQ 1 INTERACTIVE   (weighted vtime)
                      DSQ 2 BACKGROUND    (weighted vtime)
              |
        dispatch order   P-core: 0, 1, 2     E-core: 0, 2, 1
```

- **Work conserving.** Any CPU may consume any queue; placement comes from the
  dispatch order and from which idle CPU gets kicked.
- **Starvation guard.** A queue passed over for longer than the profile's limit
  is served first.
- **Preemption.** Audio wakeups preempt a P-core running a lower class. In
  `studio` and `game`, interactive wakeups preempt background work too.
- **SMT protection.** In `studio` and `game`, a P thread does not take background
  work while its sibling runs audio or interactive work.
- **Affinity.** Single-CPU tasks go straight to that CPU. Background tasks with a
  restricted mask queue with interactive work so SMT protection cannot strand
  them.

| Profile | Slices audio / interactive / background | Starvation limit | SMT protection |
|---|---|---|---|
| `studio` | 3 / 4 / 8 ms | 40 ms | yes |
| `game` | 3 / 8 / 6 ms | 60 ms | yes |
| `balanced` (default) | 4 / 6 / 15 ms | 30 ms | no |

### Telemetry

Per-CPU counters and a log2 histogram of wake-to-run latency per class live in
BPF maps, pinned under `/sys/fs/bpf/kernel-warp/` while `run` is active.
Percentiles are reported as the upper bound of their bucket.

### Topology detection

First signal available for every online CPU wins: `core_type`, Intel
`cpu_core`/`cpu_atom` lists, `cpu_capacity`, then `cpuinfo_max_freq`. Capacity
and frequency count as hybrid only below 85% of the maximum, so favoured-core
boost differences are ignored. Homogeneous machines treat every CPU as a P-core.
Up to 512 CPU ids are supported.

## Layout

```
bpf/kernel_warp.bpf.c   the scheduler
build.rs                vmlinux.h, BPF compile, libbpf link
src/topology.rs         sysfs topology detection
src/bpf_loader.rs       libbpf FFI wrapper
src/telemetry.rs        sched_ext sysfs, /proc/stat, pinned maps
src/tui.rs              `top` dashboard
src/cli.rs              commands, profiles, class lists
```

## Testing

```sh
CARGO_BUILD_JOBS=4 cargo test
# loads into the kernel without attaching:
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='sudo -E' cargo test -- --ignored
```

## License

MIT, see `LICENSE`. The BPF program is dual MIT/GPL.
