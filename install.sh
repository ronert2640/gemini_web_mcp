#!/usr/bin/env bash
# Single-command build & install script for the unified single-binary Rust `gwm`.
set -euo pipefail

INSTALL_DIR="${GWM_INSTALL_DIR:-$HOME/.local/bin}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: Rust toolchain (cargo) not found. Install from https://rustup.rs" >&2
  exit 1
fi

echo "[gwm] Building release binary (LTO thin, stripped)..."
TARGET_DIR="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}"
cargo build --manifest-path "${SCRIPT_DIR}/Cargo.toml" --target-dir "$TARGET_DIR" --release --bin gwm

mkdir -p "$INSTALL_DIR"
install -m 0755 "$TARGET_DIR/release/gwm" "${INSTALL_DIR}/gwm"

echo "[gwm] Installed: ${INSTALL_DIR}/gwm ($(du -h "${INSTALL_DIR}/gwm" | cut -f1))"

# On headless Linux, install xvfb automatically when possible so Chrome runs in full X11 mode
# via xvfb-run instead of --headless=new (which exposes HeadlessChrome and triggers Google Sign-In blocks).
if [ "$(uname -s)" = "Linux" ] && [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ] && ! command -v xvfb-run >/dev/null 2>&1; then
  SUDO=""
  if [ "$(id -u)" -eq 0 ]; then
    SUDO=""
  elif command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
    SUDO="sudo"
  else
    SUDO="UNAVAILABLE"
  fi
  if [ "$SUDO" != "UNAVAILABLE" ]; then
    echo "[gwm] Headless Linux detected without xvfb-run; installing xvfb for full X11 Chrome login..."
    if command -v apt-get >/dev/null 2>&1; then
      $SUDO env DEBIAN_FRONTEND=noninteractive apt-get update -qq && $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends xvfb xauth || true
    elif command -v dnf >/dev/null 2>&1; then
      $SUDO dnf install -y xorg-x11-server-Xvfb || true
    elif command -v yum >/dev/null 2>&1; then
      $SUDO yum install -y xorg-x11-server-Xvfb || true
    elif command -v pacman >/dev/null 2>&1; then
      $SUDO pacman -Sy --noconfirm xorg-server-xvfb || true
    elif command -v apk >/dev/null 2>&1; then
      $SUDO apk add --no-cache xvfb-run xvfb || true
    fi
  fi
fi

if [[ $(uname -s) == Linux && -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} ]]; then
  for dep in xvfb-run Xvfb xauth; do
    if ! command -v "$dep" >/dev/null 2>&1; then
      echo "[gwm] Warning: missing $dep. Install xvfb-run, Xvfb and xauth before signing in. Headless login may fail." >&2
      break
    fi
  done
fi

echo ""
echo "Next steps:"
printf '  1. export PATH=%q:$PATH\n' "$INSTALL_DIR"
echo "  2. gwm init --slots 5 --port 8765"
echo "  3. gwm up && gwm login          # remote headless Linux: gwm login --tunnel"
echo "  4. gwm doctor --probe-ui"
echo "  5. gwm connect claude --write   # or codex / pi / opencode / mcp"
