#!/usr/bin/env bash
# Load the built plugin into a private, throw-away PipeWire daemon (own runtime
# directory, no session manager, no ALSA) and check that audio flows through it.
# The running desktop audio graph and ~/.config are not touched.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
bin="$root/target/release/stemwire"
plugin="$root/target/release/libstemwire_ladspa.so"
tmp=$(mktemp -d)
pid=
player=
trap 'kill $pid $player 2>/dev/null; wait 2>/dev/null; rm -rf "$tmp"' EXIT

export XDG_RUNTIME_DIR="$tmp" PIPEWIRE_RUNTIME_DIR="$tmp" STEMWIRE_SHM="$tmp/shm"
unset PIPEWIRE_REMOTE

# The filter-chain module exactly as `install-pipewire` writes it, plugin path swapped.
module=$("$bin" install-pipewire --dry-run \
  | sed -e "s|plugin = \"[^\"]*\"|plugin = \"$plugin\"|" \
        -e 's|node.name = "stemwire_sink[^"]*"|&\n        adapter.auto-port-config = { mode = dsp position = preserve }|' \
  | sed -n '/^context.modules = \[/,$p' | sed '1d;$d')

cat > "$tmp/test.conf" <<CONF
context.properties = { core.daemon = true core.name = pipewire-0 }
context.spa-libs = {
  audio.convert.* = audioconvert/libspa-audioconvert
  support.* = support/libspa-support
}
context.modules = [
  { name = libpipewire-module-protocol-native }
  { name = libpipewire-module-access }
  { name = libpipewire-module-metadata }
  { name = libpipewire-module-spa-node-factory }
  { name = libpipewire-module-client-node }
  { name = libpipewire-module-adapter }
  { name = libpipewire-module-link-factory }
$module
]
context.objects = [
  { factory = adapter args = {
      factory.name = support.null-audio-sink node.name = out media.class = Audio/Sink
      node.driver = true priority.driver = 1000 audio.position = [ FL FR ]
      adapter.auto-port-config = { mode = dsp monitor = true position = preserve } } }
]
CONF

pipewire -c "$tmp/test.conf" >"$tmp/log" 2>&1 &
pid=$!
for _ in $(seq 50); do [ -S "$tmp/pipewire-0" ] && break; read -rt 0.1 <> <(:) || true; done
read -rt 1 <> <(:) || true

link() { timeout 5 pw-link "$1" "$2" || { echo "link $1 -> $2 failed"; timeout 5 pw-link -io; cat "$tmp/log"; exit 1; }; }
# Noise played into the plugin's sink. It only ever reaches the null sink above.
pw-cat --playback --raw --rate 48000 --channels 2 --format s16 --target 0 \
  -P '{ node.name = noise adapter.auto-port-config = { mode = dsp position = preserve } }' \
  /dev/urandom >"$tmp/player.log" 2>&1 &
player=$!
read -rt 1 <> <(:) || true

for ch in FL FR; do
  link "noise:output_$ch" "stemwire_sink:playback_$ch"
  link "stemwire_sink.output:output_$ch" "out:playback_$ch"
done
read -rt 2 <> <(:) || true

status=$("$bin" status)
echo "$status"
grep -q 'running at 48000 Hz' <<<"$status" || { echo FAIL: plugin not processing; cat "$tmp/log"; exit 1; }
grep -Eq 'rms +-[0-9]' <<<"$status" || { echo FAIL: meters are silent; exit 1; }
echo "PASS: plugin loaded and processed audio inside PipeWire"
