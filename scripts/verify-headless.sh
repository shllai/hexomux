#!/usr/bin/env bash
set -euo pipefail

# One-command standalone headless verification suite for HexoMux (zero HexoKit dependency).
# Verifies formatting, clippy, unit tests, 256-terminal mock smoke test, and the independent
# headless differential oracle (normal/alt screens, truecolor, CJK, emoji/graphemes, erase,
# scroll, wrap, resize, fragmented frames, multi-subscriber coalescing, reconnect/resync,
# daemon restart/restorable manifest, CLI lifecycle, and clean zero-leak teardown).

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

# Auto-detect cached libghostty-vt.a on Linux if GHOSTTY_VT_LIB_DIR is not already configured.
if [[ "$(uname -s)" == "Linux" && -z "${GHOSTTY_VT_LIB_DIR:-}" ]]; then
  ARCH="$(uname -m)"
  CACHE_BASE="${HOME}/.cache/hexomux-ghostty-vt/1.0.1/linux-${ARCH}"
  if [[ -f "${CACHE_BASE}/lib/libghostty-vt.a" ]]; then
    export GHOSTTY_VT_LIB_DIR="${CACHE_BASE}/lib"
    export GHOSTTY_VT_INCLUDE_DIR="${CACHE_BASE}/include"
    echo "Using cached libghostty-vt at ${GHOSTTY_VT_LIB_DIR}"
  fi
fi

echo "==> [1/6] cargo fmt --check"
cargo fmt --all -- --check

echo "==> [2/6] cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets -- -D warnings

echo "==> [3/6] cargo build --workspace --bins"
cargo build --workspace --bins

echo "==> [4/6] cargo test --workspace"
cargo test --workspace

echo "==> [5/6] Standalone independent headless oracle + 256-terminal mock smoke"
./target/debug/hexomux-oracle

SOCK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/hexomux-verify.XXXXXX")"
SOCK="${SOCK_DIR}/mock.sock"
./target/debug/hexomux-mock-server --socket "$SOCK" --terminals 256 --fps 30 &
SERVER_PID=$!
trap 'kill "$SERVER_PID" 2>/dev/null || true; wait "$SERVER_PID" 2>/dev/null || true; rm -rf "$SOCK_DIR"' EXIT
for _ in $(seq 1 50); do
  [[ -S "$SOCK" ]] && break
  sleep 0.05
done
./target/debug/hexomux-smoke-client --socket "$SOCK" --frames 300 --timeout-secs 10

echo "==> [6/6] Standalone runnable CLI demo"
./scripts/demo-cli.sh

echo "ALL HEXOMUX HEADLESS CHECKS PASSED."
