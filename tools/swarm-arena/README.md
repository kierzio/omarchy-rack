# swarm-arena

Race AI coding agents against each other on the same task, each in its own git
worktree, judge the results with your test command, and merge the winner. The
terminal UI is an F1-style pit wall that stacks well on a portrait monitor.

```text
 SWARM-ARENA  PIT WALL  20261214-005741-9583  ⏱ 2.0s  2/2 in
TASK   print the answer
VERIFY test $(sh answer.sh) = 42
┌ TIMING TOWER ──────────────────────────────────────────────────────┐
│POS DRIVER     STATE         TIME    VERIFY    DIFF        TOK  PTS │
│P1  lean       FINISHED      1.0s     PASS     +1 -0       0  100.0 │
│P2  wrong      FINISHED      2.0s     FAIL     +1 -0       0   25.0 │
└────────────────────────────────────────────────────────────────────┘
┏ lean command FINISHED 1.0s  PASS  ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┓
┃wrote answer.sh                                                     ┃
┃verify finished: exit code 0                                        ┃
┗ turns 0 · tools 0 · tok 0/0 ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┛
CHEQUERED FLAG: lean wins. Enter merges.
```

## Install

Needs Linux, git 2.36 or newer, and Rust 1.90 or newer (stable). Optional:
`bubblewrap`, which the shell tool for HTTP models requires.

```sh
CARGO_BUILD_JOBS=4 cargo install --path .
```

## Quick start

```sh
cd your-project
swarm-arena race --task "Add a --json flag to the status command" \
  --agents claude,qwen4 --verify "cargo test"
```

The race starts from `HEAD`; uncommitted changes are not visible to agents.

## Commands

| Command | Purpose |
| --- | --- |
| `race --task <p> [--repo .] [--agents a,b] [--verify "<cmd>"] [--timeout <s>] [--no-tui] [--auto-clean]` | Run agents concurrently and judge them |
| `pick <run_id\|latest> <agent> [--apply] [--force] [--keep]` | Merge (`--no-ff`) or stage one agent's work |
| `bench [--spec file.toml] [--agents a,b]` | Run a task suite and aggregate results |
| `status [--repo .]` | List runs, scores and leftover worktrees |
| `clean [--repo .] [--force]` | Remove all arena worktrees, branches and records |
| `init-config [path] [--force]` | Write a sample `arena.toml` |

`--config <file>` (or `SWARM_ARENA_CONFIG`) selects a configuration file; the
default is `arena.toml` at the repository root.

`race` exit codes: `0` there is an eligible winner (or it was merged), `2` no
eligible winner, `130` aborted, `1` error.

### Pit wall keys

| Key | Action |
| --- | --- |
| `↑` `↓` / `j` `k` | Select an agent |
| `d` / `Tab` | Diff inspector (`j` `k` `PgUp` `PgDn` `g` `G` scroll, `h` `l` switch agent, `Esc` back) |
| `Enter` | Merge the selected winner once the race is over |
| `w` | Quit and keep worktrees for a later `pick` |
| `q` / `Ctrl-C` | Abort or discard: remove worktrees and branches (patches are kept) |

## Agents

| Name | Runner |
| --- | --- |
| `claude`, `claude:<model>` | `claude -p --model sonnet --dangerously-skip-permissions --output-format stream-json --verbose --include-partial-messages`, prompt on stdin |
| `qwen4`, `qwen3`, `openai:<model>` | OpenAI-compatible `http://127.0.0.1:8088/v1/chat/completions` |
| `ollama`, `ollama:<model>` | `http://127.0.0.1:11434/api/chat` (first installed model by default) |
| any `[agents.<name>]` | `claude`, `openai`, `ollama` or `command` type from `arena.toml` |

The HTTP runners drive a multi-turn loop in which the model replies with JSON
actions: `list_files`, `read_file`, `write_file`, `edit_file`, `delete_file`,
`run` and `done`. Local servers must already be running; swarm-arena does not
start them.

### Custom commands

```toml
[agents.codex]
type = "command"
command = "codex exec --full-auto {prompt}"          # run with sh -c

[agents.script]
type = "command"
command = ["./agent.sh", "{workdir}", "{prompt}"]    # no shell
```

The working directory is the agent's worktree. `ARENA_PROMPT`, `ARENA_WORKDIR`
and `ARENA_AGENT` are set. In the string form, placeholders become quoted
variable references, so a prompt cannot inject shell syntax.

## How a race works

1. A branch `arena/<run_id>/<agent>` and a worktree are created per agent with
   `git worktree add -b`. Worktrees live under `~/.cache/swarm-arena`
   (`SWARM_ARENA_HOME` or `worktree_root` override this).
2. Agents run concurrently, each in its own process group with a time limit.
3. Each result is staged and committed (hooks skipped) **before** verification,
   so build artefacts never enter the diff. Numstat, `git status --short` and
   the full patch are recorded.
4. `--verify` runs in every worktree concurrently. Pass/fail counts are parsed
   from cargo, pytest, jest, vitest and `go test -v` output.
5. Agents are scored and ranked. Nothing touches your branch until you pick.

Run records, patches and logs are stored in `.git/swarm-arena/runs/`.

### Scoring (0–100)

With `--verify`: 60 for passing, up to 15 for tests (pass ratio, plus the share
of the highest passing count so that deleting tests costs points), up to 15 for
speed and 10 for a small diff. A failing result never outranks a passing one.
Without `--verify`: 60 for finishing, 20 for speed, 20 for a small diff. Errored
or timed-out agents lose 10; an empty diff scores 0. Only agents that pass (or,
without `--verify`, finish) are eligible to win.

Speed and diff size are crude proxies for quality. Read the diff before merging.

## Bench

Without `--spec`, three small shell tasks run in a temporary repository. A spec:

```toml
repo = "../my-project"      # relative to this file; default: the file's folder
agents = ["claude", "qwen4"]
rounds = 3
verify = "cargo test"

[[tasks]]
name = "json-flag"
prompt = "Add a --json flag to the status command."
# verify = "..."            # per-task override
```

Agent definitions come from `arena.toml` or `--config`. A JSON report is written
to the cache directory. Bench discards worktrees and branches after each race.

## Safety

Worktrees isolate *changes*, not *processes*. Know what each runner can do:

- **claude** runs with `--dangerously-skip-permissions`: it can do anything you
  can. swarm-arena warns if your main working tree changes during a race, but
  cannot detect writes elsewhere.
- **command** agents are ordinary programs with your permissions.
- **HTTP models** have file tools confined to the worktree (no `..`, no symlink
  escapes, no `.git`). Their `run` tool uses bubblewrap: no network, read-only
  filesystem except the worktree, home directory hidden apart from toolchains.
  Without bubblewrap it is disabled unless you set `allow_unsandboxed = true`.
- **`--verify` is not sandboxed.** It executes code the agents just wrote, such
  as test files and `build.rs`.
- An `arena.toml` can define commands. Review one you did not write.

Use a container or VM for untrusted tasks or repositories.

## Development

```sh
CARGO_BUILD_JOBS=4 cargo test
CARGO_BUILD_JOBS=4 cargo clippy --all-targets
CARGO_BUILD_JOBS=4 cargo build --release
```

`tests/race_e2e.rs` drives the real binary against temporary git repositories.
`tests/providers.rs` races the Claude, OpenAI and Ollama runners against fake
implementations of their protocols.

## License

MIT. See [LICENSE](LICENSE).
