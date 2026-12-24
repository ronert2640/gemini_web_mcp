#!/usr/bin/env bash
# Bundle the locally built Rust `gwm` binary into `magpie-plugin/bin/` and create a self-contained npm tarball.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PLUGIN_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${PLUGIN_DIR}/.." && pwd)"

OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
RAW_ARCH="$(uname -m)"
case "$RAW_ARCH" in
  x86_64|amd64) ARCH="x64" ;;
  aarch64|arm64) ARCH="arm64" ;;
  *) echo "Unsupported arch: $RAW_ARCH" >&2; exit 1 ;;
esac

SRC_BIN="${GWM_BIN:-}"
if [[ -z "$SRC_BIN" ]]; then
  TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
  cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --target-dir "$TARGET_DIR" --release --bin gwm
  SRC_BIN="$TARGET_DIR/release/gwm"
else
  version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$REPO_ROOT/rust/Cargo.toml")
  if [[ -z "$version" || "$("$SRC_BIN" --version)" != "gwm $version" ]]; then
    echo "GWM_BIN must match the local Rust package version ($version)" >&2
    exit 1
  fi
fi
[[ -x "$SRC_BIN" ]] || { echo "Missing executable: $SRC_BIN" >&2; exit 1; }

mkdir -p "${PLUGIN_DIR}/bin"
DST_BIN="${PLUGIN_DIR}/bin/gwm-${OS}-${ARCH}"
install -m 0755 "$SRC_BIN" "$DST_BIN"
echo "[pack-local] Bundled ${DST_BIN} ($(du -h "$DST_BIN" | cut -f1))"

cd "${PLUGIN_DIR}"
npm pack
