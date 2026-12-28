#!/usr/bin/env bash
set -euo pipefail

# Omarchy Rack — selective or full release builder & installer
# Installs binaries to ~/.local/bin and LADSPA plugins to ~/.local/lib/ladspa

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TOOLS_DIR="${ROOT_DIR}/tools"
BIN_DIR="${PREFIX_BIN:-${HOME}/.local/bin}"
LADSPA_DIR="${PREFIX_LADSPA:-${HOME}/.local/lib/ladspa}"
SHARE_DIR="${PREFIX_SHARE:-${HOME}/.local/share}"
JOBS="${CARGO_BUILD_JOBS:-4}"

ALL_TOOLS=(
  prism-desk
  ghost-display
  stemwire
  sonar-room
  swarm-arena
  hivemind
  phantom
  kernel-warp
  timewarp
  airbeam
)

usage() {
  cat <<'EOF'
Omarchy Rack Installer

Usage:
  ./install.sh list                  List all 10 tools in the suite
  ./install.sh all                   Build & install all 10 tools (Linux)
  ./install.sh <tool> [tool...]      Build & install specific tools
  ./install.sh --dry-run <targets>   Show what would be built & installed

Environment overrides:
  PREFIX_BIN      Default: ~/.local/bin
  PREFIX_LADSPA   Default: ~/.local/lib/ladspa
  CARGO_BUILD_JOBS Default: 4
EOF
}

is_valid_tool() {
  local needle="$1"
  for t in "${ALL_TOOLS[@]}"; do
    if [[ "$t" == "$needle" ]]; then
      return 0
    fi
  done
  return 1
}

install_tool() {
  local tool="$1"
  local dry_run="$2"
  local dir="${TOOLS_DIR}/${tool}"

  if [[ ! -d "$dir" ]]; then
    echo "error: missing tool directory ${dir}" >&2
    exit 1
  fi

  echo "==> [${tool}] building release binary..."
  if [[ "$dry_run" == "1" ]]; then
    echo "    (dry-run) cargo build --release --manifest-path ${dir}/Cargo.toml"
    echo "    (dry-run) install -> ${BIN_DIR}/${tool}"
    return 0
  fi

  if [[ "$tool" == "kernel-warp" ]]; then
    (cd "$dir" && CARGO_BUILD_JOBS="$JOBS" ./install.sh)
    return 0
  fi

  (cd "$dir" && CARGO_BUILD_JOBS="$JOBS" cargo build --release)
  mkdir -p "$BIN_DIR"
  install -Dm755 "${dir}/target/release/${tool}" "${BIN_DIR}/${tool}"
  echo "    installed ${BIN_DIR}/${tool}"

  case "$tool" in
    stemwire)
      mkdir -p "$LADSPA_DIR"
      install -Dm755 "${dir}/target/release/libstemwire_ladspa.so" "${LADSPA_DIR}/libstemwire_ladspa.so"
      echo "    installed ${LADSPA_DIR}/libstemwire_ladspa.so"
      ;;
    sonar-room)
      mkdir -p "$LADSPA_DIR"
      install -Dm755 "${dir}/target/release/libsonar_room_ladspa.so" "${LADSPA_DIR}/libsonar_room_ladspa.so"
      echo "    installed ${LADSPA_DIR}/libsonar_room_ladspa.so"
      ;;
  esac
}

main() {
  if [[ $# -eq 0 ]]; then
    usage
    exit 0
  fi

  local dry_run="0"
  local targets=()

  for arg in "$@"; do
    case "$arg" in
      -h|--help)
        usage
        exit 0
        ;;
      --dry-run)
        dry_run="1"
        ;;
      list)
        printf '%s\n' "${ALL_TOOLS[@]}"
        exit 0
        ;;
      all)
        targets=("${ALL_TOOLS[@]}")
        ;;
      *)
        if is_valid_tool "$arg"; then
          targets+=("$arg")
        else
          echo "error: unknown tool '${arg}'. Run './install.sh list' to see available tools." >&2
          exit 1
        fi
        ;;
    esac
  done

  if [[ ${#targets[@]} -eq 0 ]]; then
    usage
    exit 1
  fi

  for tool in "${targets[@]}"; do
    install_tool "$tool" "$dry_run"
  done

  echo ""
  echo "Done. Ensure ${BIN_DIR} is on your PATH."
}

main "$@"
