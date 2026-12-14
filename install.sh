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
cargo build --manifest-path "${SCRIPT_DIR}/Cargo.toml" --release --bin gwm

mkdir -p "$INSTALL_DIR"
install -m 0755 "${SCRIPT_DIR}/target/release/gwm" "${INSTALL_DIR}/gwm"

echo "[gwm] Installed: ${INSTALL_DIR}/gwm ($(du -h "${INSTALL_DIR}/gwm" | cut -f1))"
echo ""
echo "Next steps:"
echo "  1. Ensure ${INSTALL_DIR} is in your PATH"
echo "  2. gwm init --slots 5 --port 8765"
echo "  3. gwm up && gwm login"
echo "  4. gwm doctor --probe-ui"
echo "  5. gwm connect claude --write   # or codex / pi / opencode / mcp"
