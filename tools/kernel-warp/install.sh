#!/usr/bin/env bash
# Build and install kernel-warp for the current user. Does not start it.
set -euo pipefail
cd "$(dirname "$0")"

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
bindir="${BINDIR:-$HOME/.local/bin}"
datadir="${DATADIR:-$HOME/.local/share/kernel-warp}"

messages=$(cargo build --release --message-format=json-render-diagnostics)
out_dir=$(printf '%s\n' "$messages" |
    grep '"reason":"build-script-executed"' |
    grep 'kernel-warp' |
    sed -n 's/.*"out_dir":"\([^"]*\)".*/\1/p' |
    tail -n1)
[ -f "$out_dir/kernel_warp.bpf.o" ] || { echo "BPF object not found" >&2; exit 1; }

install -Dm755 target/release/kernel-warp "$bindir/kernel-warp"
install -Dm644 "$out_dir/kernel_warp.bpf.o" "$datadir/kernel_warp.bpf.o"
echo "installed $bindir/kernel-warp and $datadir/kernel_warp.bpf.o"
