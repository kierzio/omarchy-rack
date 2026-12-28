# phantom

A local voice-to-action copilot for Hyprland. Speak a sentence, and phantom
turns it into a short list of **strictly typed actions** and runs them.

```console
$ phantom dry-run "dim the mackies, kill ollama, and pause the music"
DRY RUN: 3 action(s) via fast router in 0.75 ms
  1. [plan] send `dim on` to /run/user/1000/aurora-mon.sock (fallback: monctl)
     {"tool":"monitor_dim","args":{"state":"on"}}
  2. [plan] run: aurora-ai stop
     {"tool":"stop_ai","args":{}}
  3. [plan] media: pause (playerctl, else MPRIS over busctl)
     {"tool":"media","args":{"action":"pause"}}
```

- **Fast.** A deterministic parser routes commands in under a millisecond
  (release build, cold start, on the development machine). This is routing
  time only; speech-to-text and the action itself take longer.
- **Local.** No cloud calls. The optional LLM fallback refuses non-loopback
  endpoints unless you opt in.
- **Closed.** There is no "run a command" tool, and nothing is passed to a shell.

## Install

Needs Rust 1.89 or newer and Linux.

```sh
cargo build --release
install -Dm755 target/release/phantom ~/.local/bin/phantom
```

## Commands

| Command | What it does |
|---|---|
| `phantom do <text>` | Parse and execute |
| `phantom dry-run <text>` | Parse and show the plan; changes nothing |
| `phantom tools` | List the allowlist (`--json` for JSON Schema) |
| `phantom listen` | Record one utterance with Superwhisper, then execute it |
| `phantom daemon` | Watch for triggers |
| `phantom history` | Recently executed commands |

Global flags: `--json`, `--llm`, `--endpoint`, `--model`, `--llm-timeout`.
`listen` also takes `--max-seconds` and `--dry-run`.

Exit status: `0` success, `1` an action failed, `2` not understood (nothing ran).

## What you can say

Join commands with "and", "then", a comma, a semicolon or a full stop.

| Area | Examples |
|---|---|
| Volume | "set volume to -24", "volume to minus eighteen", "turn it up", "a bit quieter", "turn volume down by 2 dB" |
| Mute, dim | "mute", "unmute speakers", "dim the mackies", "undim" |
| Matrix, EQ | "mono check", "back to stereo", "solo left", "side only", "swap left and right", "flip polarity", "bypass eq" |
| Windows | "focus firefox", "move firefox to the left screen", "put it on the portrait monitor", "snap window left", "fullscreen", "toggle floating" |
| Workspaces | "workspace 3", "move this window to workspace 5" |
| AI, GPU | "kill ollama", "free vram", "gaming mode", "ai mode", "gpu daily" |
| Media | "pause spotify", "resume", "skip track", "previous song", "play pause" |
| Other | "stay awake", "allow sleep", "lights warm", "notify me that the build finished" |

Monitor names: `left`, `right`, `center`, `main` (largest), `portrait`,
`landscape`, `next`, or a connector such as `DP-2`.

"notify me …" takes the rest of the sentence as the message, so say it last.

## Safety model

Speech recognition mishears, and language models invent things. So:

1. **One closed enum.** `PhantomAction` is the only executable type. Unknown
   tools, extra fields and wrong types are rejected.
2. **Bounded values.** Volume is −96…0 dB, a relative step is at most ±12 dB,
   workspaces are 1…99, and names have a restricted character set, so no spoken
   text can reach Hyprland's Lua evaluator.
3. **Whole-clause matching.** "I was going to mute the speakers yesterday" does
   nothing.
4. **All or nothing.** One unrecognised clause rejects the whole utterance.
5. **Negation is refused.** "Don't mute" runs nothing and is never handed to the
   LLM.
6. **Stop on failure.** If a step fails, later steps are skipped.
7. **No replays.** `listen` only accepts a transcript newer than the one that
   existed before it started recording.

Within the allowlist, actions run without confirmation, including `stop_ai`
and GPU profile changes. Use `dry-run` to check a phrase first.

## LLM fallback

With `--llm`, an utterance the parser cannot handle goes to an OpenAI-compatible
server. The default is `http://127.0.0.1:8088/v1` (llama.cpp); if nothing is
listening there, Ollama on `:11434` is tried. Every returned call is validated
against the enum, and one bad call rejects the reply.

```sh
phantom do --llm "it's too loud in here"
phantom do --llm --endpoint http://127.0.0.1:11434/v1 --model qwen3.5:9b "…"
```

## Voice

`phantom listen` starts Superwhisper, waits, then executes what you said.
Recording ends on Enter (in a terminal), when you stop it with Superwhisper's
own shortcut, or after `--max-seconds` (default 15). Bound to a key, there is no
Enter, so use one of the other two:

```lua
-- ~/.config/hypr/bindings.lua
hl.bind("SUPER + ALT + P", hl.dsp.exec_cmd("phantom listen"))
```

> **Auto-paste:** if Superwhisper's auto-paste is on, the transcript is also
> typed into whatever window is focused, including a terminal running phantom.
> To turn that off (this affects all your dictation):
> `superwhisper general set autoPasteEnabled false`

## Daemon

```sh
phantom daemon                 # trigger file only
phantom daemon --journal       # also journal lines tagged phantom-trigger
phantom daemon --dictation     # also dictations starting with "phantom"
phantom daemon --dry-run       # log plans without executing
```

```sh
echo "mono check" >> "$XDG_RUNTIME_DIR/phantom/trigger"
echo "skip track" | systemd-cat -t phantom-trigger
```

Anything running as your user can write these triggers. Triggers queued while
the daemon was stopped are discarded. With `--dictation`, speech is ignored
unless it starts with the wake word (`--wake-word` changes it).

As a user service, `~/.config/systemd/user/phantom.service`:

```ini
[Unit]
Description=phantom voice-to-action daemon
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=%h/.local/bin/phantom daemon --dictation
Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin
Restart=on-failure

[Install]
WantedBy=graphical-session.target
```

The session must export `HYPRLAND_INSTANCE_SIGNATURE` to systemd for window
commands to work.

## Backends and configuration

| Feature | Primary | Fallback |
|---|---|---|
| Studio monitor | `$XDG_RUNTIME_DIR/aurora-mon.sock` | `monctl` |
| Windows | Hyprland socket (Lua and legacy dispatch) | — |
| Media | `playerctl` | MPRIS via `busctl` |
| Caffeinate | `omarchy-toggle-idle` | `systemd-inhibit` |
| GPU, AI, lights | `gpu-budget`, `aurora-ai`, `aurora-glow` | — |

The Aurora tools are specific to one rig. Without them, those commands fail with
a clear error and everything else works.

Overrides: `PHANTOM_AURORA_SOCK`, `PHANTOM_HYPR_SOCK`, `PHANTOM_HYPR_DIALECT`
(`auto`, `lua`, `legacy`), `PHANTOM_MONCTL`, `PHANTOM_GPU_BUDGET`,
`PHANTOM_AURORA_AI`, `PHANTOM_AURORA_GLOW`, `PHANTOM_PLAYERCTL`,
`PHANTOM_BUSCTL`, `PHANTOM_SUPERWHISPER`, `PHANTOM_NOTIFY_SEND`,
`PHANTOM_IDLE_TOGGLE`, `PHANTOM_SYSTEMD_INHIBIT`, `PHANTOM_JOURNALCTL`,
`PHANTOM_ENDPOINT`, `PHANTOM_MODEL`, `PHANTOM_ALLOW_REMOTE_LLM=1`.

History is stored in `$XDG_STATE_HOME/phantom/history.jsonl` (mode `0600`). It
contains what you said; delete the file to clear it.

## Layout

| File | Contents |
|---|---|
| `src/tools.rs` | `PhantomAction`, schema, executor |
| `src/fast_router.rs` | Deterministic parser |
| `src/llm_router.rs` | LLM fallback and validation |
| `src/voice.rs` | Superwhisper capture and cues |
| `src/hypr.rs` | Window and monitor resolution, dispatch |
| `src/daemon.rs` | Trigger watcher |
| `src/system.rs` | Configuration, shell-free process runner |
| `src/history.rs`, `src/cli.rs`, `src/main.rs` | History and CLI |

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

Tests use mock sockets and a mock HTTP server, and do not change the desktop.

## License

MIT
