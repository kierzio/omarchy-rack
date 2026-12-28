# sonar-room

Open-source room and headphone correction for PipeWire. It has two parts:

- `sonar-room`: command-line tool and daemon that measures, designs, imports and
  switches correction filters.
- `libsonar_room_ladspa.so`: stereo LADSPA plugin that PipeWire's filter-chain
  runs. It convolves up to 16 384 taps per channel with no added latency.

The two talk through a lock-free shared-memory block, so changing profiles
crossfades while audio plays, with no PipeWire restart.

Not affiliated with Sonarworks.

## Build and install

```sh
cargo build --release
cargo test
install -Dm755 target/release/sonar-room ~/.local/bin/sonar-room
install -Dm755 target/release/libsonar_room_ladspa.so ~/.local/lib/ladspa/libsonar_room_ladspa.so
```

Requires PipeWire with `pactl` and `pw-cat`. If your Cargo config sets
`target-cpu=native`, the binaries only run on CPUs like the one that built them.

## Set up the audio path

```sh
sonar-room install-pipewire --dry-run   # look first
sonar-room install-pipewire             # writes ~/.config/pipewire/pipewire.conf.d/60-sonar-room.conf
systemctl --user restart pipewire pipewire-pulse wireplumber
pactl set-default-sink sonar_room_sink
```

This adds a sink called **Sonar Room Correction**. Audio is corrected only when
it plays into that sink. By default its output is pinned to the hardware sink
behind your current default; use `--target <sink>` to choose another, or
`--follow` to leave routing to WirePlumber. The module is marked `nofail`, so a
problem with it cannot stop PipeWire from starting. To uninstall, delete the
config file and restart PipeWire.

## Use

| Command | What it does |
|---|---|
| `profile list` / `profile set <name>` / `profile remove <name>` | Manage profiles |
| `curve <name>` | ASCII frequency response and filter table |
| `import-autoeq <file> --name <n>` | Import an AutoEQ `ParametricEQ.txt` |
| `export-ir <profile> <out.wav>` | 32-bit float stereo impulse response |
| `measure` | Sweep your speakers and build a correction |
| `daemon` (`--once`) | Load the right profile when the output device changes |
| `install-pipewire` | Write the filter-chain config |
| `bypass on\|off`, `mix <0-100>` | A/B comparison and wet/dry |
| `status` | What is loaded and where it plays |

## Built-in profiles

Know where each one comes from before trusting it.

| Profile | Source |
|---|---|
| `flat` | Identity |
| `sennheiser-hd280pro` | oratory1990 measurement, via AutoEq |
| `sennheiser-hd458bt` | **Proxy:** oratory1990 HD 450BT (sibling model), via AutoEq |
| `mackie-cr3` | **Estimate**, hand-tuned from review descriptions |
| `austrian-audio-hix25bt` | **Estimate**, hand-tuned |
| `airpods-pro-3` | **Estimate**, hand-tuned from review descriptions |

The estimates are gentle tone adjustments, not calibrations. Replace them by
measuring, or by importing a measured EQ with `import-autoeq` under a new name
and pointing a device rule at it.

## Measuring a room

You need a measurement microphone at the listening position.

```sh
pactl list short sources                       # find the mic
sonar-room measure --name desk --input <mic> --mic-cal umik.txt --f-max 500 --apply
```

A sweep plays through the left and then the right speaker. **It is loud: take
headphones off your ears and start with the volume low.** `--f-max 500`
corrects only the region where the room dominates, which is usually the best
starting point, and is advisable with an uncalibrated microphone.

- `--target flat|house|<file>` picks the target (default `house`: +4 dB bass
  shelf, gentle treble tilt).
- Boost never exceeds +6 dB, and nothing is boosted below the speaker's detected
  roll-off. A matching preamp keeps the filter below full scale.
- To record with other equipment: `measure --write-sweep sweep.wav`, record it
  once per channel at 48 kHz, then `measure --recording left.wav right.wav`.

## Automatic switching

`sonar-room daemon` listens to `pactl subscribe` (no polling). It finds the
hardware behind the sonar-room sink's output (or behind the default sink, if the
filter chain is not running), following virtual sinks on the way, and loads the
matching profile. A manual `profile set` stays until the device changes.

Limits:

- The daemon changes the filter, not the routing. With a pinned output, picking
  another device as the default bypasses correction. Move the "Sonar Room
  Correction" output stream in your mixer to correct that device instead.
- Headphones in an interface's headphone jack usually look identical to the
  speakers on its line outputs. Select the profile by hand.

Rules are checked in order, yours before the built-in ones, against the sink's
name, description and active port. `~/.config/sonar-room/config.toml`:

```toml
fallback = "flat"

[[rule]]
match = "minifuse"
profile = "desk"
```

To run it at login, see `contrib/sonar-room.service`. `/dev/shm` is cleared on
reboot, so without the daemon run `profile set` once after booting; until then
the plugin passes audio through unchanged.

## How it works

- **Convolver:** the first 128 taps run as a direct FIR; the rest as uniform
  partitioned overlap-save FFT. No allocation on the audio thread, verified by a
  test with a counting allocator.
- **Shared memory** (`/dev/shm/sonar-room-<uid>`): two filter slots guarded by
  sequence counters, an active index and a generation counter.
- **Design:** every filter is minimum phase, built with the folded real
  cepstrum, with the +6 dB ceiling enforced on the finished taps.
- **Measurement:** Farina exponential sine sweep and inverse filter, windowed,
  1/6-octave smoothed.
- Filters are designed for 48 kHz; the filter chain is pinned to that rate.

## License

MIT, see `LICENSE`. Two headphone profiles contain AutoEq data under its own MIT
license, see `profiles/LICENSE-AutoEq`.
