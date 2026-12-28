# timewarp

**Try any command without consequences, and keep a way back when you can't.**

`timewarp` is two tools for Linux in one binary:

- **Ephemeral sandboxes.** `timewarp run` clones a directory with reflinks, runs
  your command in the clone, shows exactly what changed, and then throws it away
  or applies it.
- **A Btrfs time machine.** Tagged read-only snapshots, fast tree diffs,
  retention plans, rollback instructions, a pacman hook and a terminal UI.

```console
$ timewarp run --vaporize -- sh -c 'sed -i s/beta/BETA/ notes.txt; rm old.log; touch new.rs'
timewarp: cloned /home/me/project (412 entries) in 14ms
timewarp: command exited 0; 1 added, 1 modified, 1 removed (-2.1 KiB net)
  A new.rs
  M notes.txt (content)
  D old.log
timewarp: vaporized sandbox; /home/me/project is untouched
```

## Install

Requirements: Linux, Rust 1.88 or newer, GNU coreutils `cp`. Btrfs features need
`btrfs-progs`. `bubblewrap` (`bwrap`) is strongly recommended.

```sh
cargo build --release
install -Dm755 target/release/timewarp ~/.local/bin/timewarp
```

Reflink clones need Btrfs, XFS (with reflink) or another filesystem that supports
them. Elsewhere `timewarp run` still works, but makes full copies.

## Commands

| Command | Purpose |
|---|---|
| `status [--json]` | Btrfs mounts, subvolumes, snapshots, free space |
| `list [--json] [--subvol P]` | Tagged snapshots |
| `list --keep N` | Pruning plan (prints commands, deletes nothing) |
| `list --rollback NAME` | Rollback instructions (prints, runs nothing) |
| `snap <label> [--subvol /] [--dry-run]` | Read-only tagged snapshot |
| `diff <a> <b> [--content]` | Compare trees or files |
| `run [opts] -- <cmd...>` | Run a command in a disposable clone |
| `hook-template [--part hook\|script]` | pacman pre-transaction hook |
| `ui` | Interactive timeline |

## Sandboxes: `timewarp run`

```sh
timewarp run -- cargo update                  # review, then answer y/N/d
timewarp run --commit -- ./refactor.sh        # apply if the command succeeds
timewarp run --vaporize -- make install       # see what it would touch
timewarp run --keep-on-fail -- ./flaky.sh     # keep the clone to debug
timewarp run --dir ~/src/app -- npm install
```

| Flag | Effect |
|---|---|
| *(none)* | On a terminal, ask. Otherwise **discard**. |
| `--commit` | Apply changes if the command exits 0 |
| `--vaporize` | Always discard |
| `--keep-on-fail` | Keep the clone when the command fails |
| `--dir PATH` | Directory to clone (default: current) |
| `--no-isolate` | Don't use `bwrap` |

**Exit status** is that of your command (`128+N` if killed by signal `N`, `127`
if not found). `125` means `timewarp` itself failed, for example on a commit
conflict. The command's stdin and stdout pass straight through; `timewarp`
reports on stderr.

The command sees `TIMEWARP_SANDBOX` (the clone) and `TIMEWARP_TARGET` (the real
directory).

### What a commit guarantees

- **Conflict check first.** If anything you are about to overwrite or delete
  changed in the real directory while the sandbox was live, nothing is applied
  and the sandbox is kept.
- **All or nothing on errors.** Operations are journaled; any failure rolls the
  directory back.
- **Each modified file is replaced by an atomic rename** when the sandbox is on
  the same subvolume.

It is *not* atomic as a whole: other processes can observe a partly applied
change set, and a power cut or `SIGKILL` mid-commit can leave one behind. Take a
snapshot first if that matters.

### What is and isn't contained

With `bwrap`, the clone is mounted over the real path, so both relative and
absolute paths into the directory hit the clone, and background processes are
killed when the command exits.

**This is a safety net, not a security boundary.** Only the chosen directory is
cloned. The command can still write elsewhere (`$HOME`, `/tmp`, a parent `.git`
when you sandbox a subdirectory), use the network and talk to services. Do not
run hostile code with it.

Without `bwrap` (missing, unusable or `--no-isolate`) the command simply runs
with the clone as its working directory, so absolute paths and absolute symlinks
reach the real files. `bwrap` also prevents privilege gain: use `--no-isolate`
if the command needs `sudo`.

### Where clones live

The first usable location outside the target, preferring the same subvolume:
`$XDG_CACHE_HOME/timewarp/sandboxes`, then `.timewarp-sandboxes` next to the
target, then the temp directory. Override with `TIMEWARP_SANDBOX_DIR`. Session
directories are mode `0700` and removed on exit, including after `SIGINT`,
`SIGTERM` or `SIGHUP`. After a `SIGKILL` or crash, delete leftovers by hand.

### Limits

- `/` and directories containing mount points are refused.
- Nested subvolumes are copied, and compared, as ordinary directories.
- Timestamp-only changes (`touch`) are ignored and not committed.
- Hard links between a changed file and an unchanged one are broken by a commit.
- Ownership changes are not detected.
- Cloning is cheap but not free: the tree is walked and each file reflinked, so
  cost grows with the number of files.

## Diff

```sh
timewarp diff /.snapshots/1/snapshot / --content
```

Compares type, permissions, size, mtime, symlink targets and BLAKE3 content
hashes in parallel. Files of equal size are always hashed. Mount points and
nested subvolumes are not entered. Exit status: `0` identical, `1` different,
`2` error or incomplete (for example unreadable files; try `sudo`).

## Snapshots

```sh
sudo timewarp snap before-upgrade                 # snapshot /
timewarp snap wip --subvol ~/work                 # your own subvolume
timewarp list
timewarp list --keep 5                            # what could be pruned
timewarp list --rollback tw_20260101T120000Z_before-upgrade
```

Snapshots are named `tw_<UTC time>_<label>` and stored in
`<subvolume>/.timewarp/snapshots/`. `list` searches every Btrfs mount point; add
`--subvol` for subvolumes that are not mount points.

`snap` tries unprivileged `btrfs` first and then `sudo -n`, so it never prompts
for a password. `status` does the same to list subvolumes.

`timewarp` **never deletes a snapshot or performs a rollback.** It prints the
commands for you to review. Rollback instructions cover moving nested
subvolumes (such as snapper's `.snapshots`) into the restored tree. Read them
fully first, and keep live boot media at hand.

A snapshot is not a backup: it lives on the same disk.

## pacman hook

```sh
sudo install -Dm755 "$(command -v timewarp)" /usr/local/bin/timewarp
timewarp hook-template --part script | sudo install -Dm755 /dev/stdin /usr/local/lib/timewarp/pre-transaction
timewarp hook-template --part hook   | sudo install -Dm644 /dev/stdin /etc/pacman.d/hooks/05-timewarp.hook
```

The hook runs as root, which is why the binary must be copied somewhere only
root can write. It skips with `TIMEWARP_SKIP=1`, checks free space, and reports
what retention would prune. A failed snapshot does not block the transaction
unless you uncomment `AbortOnFail`. If you already use snapper with `snap-pac`,
you don't need both.

## Terminal UI

`timewarp ui` shows a timeline from the oldest snapshot to the live subvolumes.

| Key | Action |
|---|---|
| `h` `l` / `←` `→` | Scrub the timeline |
| `j` `k` / `↓` `↑` | Move in the focused pane |
| `Space` | Mark the comparison base |
| `Enter` | Compare mark → selection; on a change, show its line diff |
| `r` | Rollback instructions for a tagged snapshot |
| `Tab` / `Esc` | Switch pane / go back |
| `q` | Quit |

Without a mark, `Enter` on a tagged snapshot compares it with its live source.
The UI never modifies anything. Reading root-only snapshots requires `sudo`.

## Development

```sh
CARGO_BUILD_JOBS=4 cargo test
cargo clippy --all-targets -- -D warnings
```

Tests work entirely in temporary directories. One creates a scratch subvolume
under `target/` to exercise real snapshots, and is skipped where that isn't
possible; the `bwrap` containment test is likewise skipped without `bwrap`.

| Module | Contents |
|---|---|
| `src/btrfs.rs` | mountinfo and subvolume parsing, snapshots, pruning, rollback |
| `src/diff.rs` | parallel BLAKE3 tree diff, unified line diff |
| `src/sandbox.rs` | clone, run, change detection, transactional commit |
| `src/hooks.rs` | ALPM hook templates |
| `src/tui.rs` | ratatui timeline |
| `src/cli.rs` | argument parsing and output |

## License

[MIT](LICENSE)
