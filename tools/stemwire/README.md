# stemwire

Real-time 4-stem separator and mixer inside PipeWire: **Vocals, Drums, Bass, Other**,
each with its own fader, mute, solo and meter.

Two artifacts:

| Artifact | What it is |
| --- | --- |
| `stemwire` | CLI and terminal mixer, plus offline WAV stem splitting (DSP or ONNX) |
| `libstemwire_ladspa.so` | Stereo LADSPA plugin that PipeWire's filter-chain loads |

They talk through a small lock-free shared memory block, so a fader move takes effect
while audio is playing.

**What to expect.** The live path is signal processing, not a neural network. It
separates by position in the stereo field, frequency, and how steady or transient a
sound is. That works well for centred vocals, drums and bass in a typical mix, but
stems bleed into each other: it is not Demucs quality. For that, use
`stemwire split` with a model.

## Build and install

Requires a stable Rust toolchain and, to run live, PipeWire with LADSPA filter-chain
support.

```sh
CARGO_BUILD_JOBS=4 cargo test
CARGO_BUILD_JOBS=4 cargo build --release
install -Dm755 target/release/stemwire ~/.local/bin/stemwire
install -Dm755 target/release/libstemwire_ladspa.so ~/.local/lib/ladspa/libstemwire_ladspa.so
```

If your cargo config sets `target-cpu=native`, the binaries only suit this machine's CPU.

## Hook it into PipeWire

```sh
stemwire install-pipewire --dry-run     # see the config first
stemwire install-pipewire               # writes ~/.config/pipewire/pipewire.conf.d/60-stemwire.conf
systemctl --user restart pipewire pipewire-pulse wireplumber
```

This adds a sink called **Stemwire 4-Stem Mixer**. Route an application to it (in
`pavucontrol`, `wpctl`, or your desktop's audio panel), or make it the default output.

- It writes only its own drop-in file, and refuses to overwrite one it did not write.
- It does not change your default sink or touch other config files.
- Output follows the default sink. **If you make stemwire the default sink, pin its
  output** so it has somewhere to go:
  `stemwire install-pipewire --target <node.name>` (find names with `wpctl inspect`).
- To uninstall, delete the file and restart PipeWire.

`scripts/pipewire-sandbox-test.sh` loads the built plugin into a private, temporary
PipeWire daemon and checks that audio flows, without touching your running audio.

## Use

```sh
stemwire tui                       # four-fader mixer
stemwire status                    # state, meters, installation
stemwire set vocals -6             # gain in dB, -60 (silent) to +12
stemwire set drums solo            # mute | unmute | solo | unsolo
stemwire preset karaoke            # flat | karaoke | drums-only | bass-isolate | acapella
stemwire bypass on                 # unseparated audio, same latency
stemwire split song.wav --out stems/
stemwire models
```

TUI keys: `←/→` select, `↑/↓` ±1 dB, `PgUp/PgDn` ±6 dB, `0` reset, `m` mute,
`s` solo, `b` bypass, `1`–`5` presets, `q` quit.

A preset replaces the whole mix: it resets gains and clears solos and bypass. Settings
live in `/dev/shm/stemwire-<uid>` and reset on reboot. Meters are post-fader.

## How the separation works

Each short-time Fourier frame (2048 samples, 75 % overlap) is split into four
spectra that add up exactly to the input.

1. **Drums:** median-filter Harmonic/Percussive Source Separation. A median over
   the past ~180 ms finds steady content, a median over neighbouring frequencies finds
   broadband hits. In the low end, sudden energy above the time median also counts,
   which catches kick drums.
2. **Bass:** the non-percussive part, weighted by a Linkwitz-Riley 4th-order
   low-pass response at 180 Hz. The response is applied zero-phase in the frequency
   domain rather than as IIR biquads, so that it and its complement sum to exactly 1.
3. **Vocals:** the phase-coherent centre of what remains, between about 300 Hz and 5 kHz.
4. **Other:** everything left, including stereo width.

So with every fader at 0 dB the output is the input, delayed (the unit tests check
this to within 1e-4).

### Limitations

- **Latency:** 2048 samples (42.7 ms at 48 kHz), 4096 at 88.2/96 kHz, 8192 at
  176.4/192 kHz. PipeWire is not told about it, so video may need a manual A/V offset.
- Anything centred in the vocal band lands in Vocals (snare tails, lead synths, guitar).
- The first ~90 ms of a new note can be heard as percussive.
- A kick's low sustain can leak into Bass, and bass harmonics above 180 Hz into
  Vocals or Other.
- Mono material has no stereo cue, so the whole vocal band counts as centre.

### Real-time safety

The plugin's `run()` does not allocate, lock or make system calls; a test with a
counting allocator enforces the allocation part. Panics are caught at the C boundary.
On the development machine one frame took 0.2 ms (median) at 48 kHz against a 10.7 ms
hop.

## Neural splitting (optional, offline)

`split` loads ONNX Runtime at run time from `$ORT_DYLIB_PATH`, defaulting to
`/opt/superwhisper/lib/libonnxruntime.so`. No weights are bundled. Put models in
`~/.local/share/stemwire/models/` (or pass `--model`, or set `STEMWIRE_MODEL`).

| Model type | Expected tensors | Notes |
| --- | --- | --- |
| Demucs waveform export | `[1,2,N]` → `[1,S,2,N]`, S ≥ 4 in drums, bass, other, vocals order | Exports that also need a spectrogram input are not supported |
| MDX-Net | `[1,4,F,T]` → `[1,4,F,T]` | File name must contain `vocals`, `drums`, `bass`, `other` or `inst`; use `--n-fft` if yours differs from the default |

Stems that no MDX model covers are filled in by the DSP separator. Without any model,
or with `--dsp`, `split` uses the DSP alone. Output is 32-bit float stereo WAV at the
input's sample rate.

The runner is tested against small synthetic ONNX models of both layouts, **not against
real Demucs or MDX weights**, so check the output of a new model by ear.

## Layout

```
src/lib.rs, separator.rs, engine.rs, shm.rs, ladspa.rs   plugin library
src/main.rs, cli.rs, control.rs, tui.rs                  binary
src/onnx.rs, split.rs, resample.rs, pipewire.rs
tests/ladspa_abi.rs                                      C ABI and allocation test
```

## License

MIT, see `LICENSE`.
