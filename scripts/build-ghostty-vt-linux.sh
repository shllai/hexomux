#!/usr/bin/env bash
set -euo pipefail

# Build and cache the pinned libghostty-vt 1.0.1 static library on Linux.
# Outputs:
#   <OUT_DIR>/lib/libghostty-vt.a
#   <OUT_DIR>/include/ghostty/vt.h
#
# Usage:
#   scripts/build-ghostty-vt-linux.sh [OUT_DIR]
# Then export:
#   export GHOSTTY_VT_LIB_DIR="<OUT_DIR>/lib"
#   export GHOSTTY_VT_INCLUDE_DIR="<OUT_DIR>/include"

VERSION="1.0.1"
SRC_URL="https://release.files.ghostty.org/libghostty-vt/${VERSION}/libghostty-vt-${VERSION}.tar.gz"
SRC_SHA256="333dfce97641ef9b536bb9e08907ad86abaaada50e8f7417b70d9284adef37aa"
DEPS_URL="https://release.files.ghostty.org/libghostty-vt/${VERSION}/libghostty-vt-${VERSION}-deps.tar.gz"
DEPS_SHA256="91a4e10960a52bf5bf4b15aa2a2cddaff8a89d6cd903d3055bda4fd17de3356d"

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64)  ZIG_TARGET="x86_64-linux-gnu" ;;
  aarch64) ZIG_TARGET="aarch64-linux-gnu" ;;
  *)
    echo "Unsupported Linux architecture: $ARCH" >&2
    exit 1
    ;;
esac

OUT_DIR="${1:-${HOME}/.cache/hexomux-ghostty-vt/${VERSION}/linux-${ARCH}}"
LIB_FILE="${OUT_DIR}/lib/libghostty-vt.a"
HDR_FILE="${OUT_DIR}/include/ghostty/vt.h"
STAMP_FILE="${OUT_DIR}/.sha256"

if [[ -f "$LIB_FILE" && -f "$HDR_FILE" && -f "$STAMP_FILE" ]] && [[ "$(cat "$STAMP_FILE")" == "${SRC_SHA256}" ]]; then
  echo "Using cached libghostty-vt ${VERSION} at ${OUT_DIR}"
  exit 0
fi

# Locate Zig 0.17.x
ZIG_BIN="${ZIG:-}"
if [[ -z "$ZIG_BIN" ]]; then
  if command -v zig >/dev/null 2>&1 && zig version 2>/dev/null | grep -q '^0\.17\.'; then
    ZIG_BIN="$(command -v zig)"
  elif [[ -x "${HOME}/.local/share/mise/installs/zig/0.17.1/zig" ]]; then
    ZIG_BIN="${HOME}/.local/share/mise/installs/zig/0.17.1/zig"
  fi
fi

if [[ -z "$ZIG_BIN" ]]; then
  echo "Zig 0.17.x not found. Set ZIG=/path/to/zig or install Zig 0.17.1." >&2
  exit 1
fi

echo "Building libghostty-vt ${VERSION} for ${ZIG_TARGET} using $("$ZIG_BIN" version)..."
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/hexomux-ghostty-vt.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

curl -fsSL "$SRC_URL" -o "${WORK_DIR}/src.tar.gz"
echo "${SRC_SHA256}  ${WORK_DIR}/src.tar.gz" | sha256sum -c -

curl -fsSL "$DEPS_URL" -o "${WORK_DIR}/deps.tar.gz"
echo "${DEPS_SHA256}  ${WORK_DIR}/deps.tar.gz" | sha256sum -c -

tar -xzf "${WORK_DIR}/src.tar.gz" -C "$WORK_DIR"
tar -xzf "${WORK_DIR}/deps.tar.gz" -C "$WORK_DIR"

SRC_DIR="${WORK_DIR}/libghostty-vt-${VERSION}"
DEPS_DIR="${WORK_DIR}/libghostty-vt-${VERSION}-deps"
VER_STR="$VERSION"
if [[ -f "${SRC_DIR}/VERSION" ]]; then
  VER_STR="$(tr -d '[:space:]' < "${SRC_DIR}/VERSION")"
fi
LIB_VER_STR="$VERSION"
if [[ -f "${SRC_DIR}/LIB_VERSION" ]]; then
  LIB_VER_STR="$(tr -d '[:space:]' < "${SRC_DIR}/LIB_VERSION")"
fi

mkdir -p "$OUT_DIR"
(
  cd "$SRC_DIR"
  ZIG_GLOBAL_CACHE_DIR="${WORK_DIR}/zig-global" "$ZIG_BIN" build \
    -Demit-lib-vt \
    -Doptimize=ReleaseFast \
    -Dsimd=true \
    "-Dtarget=${ZIG_TARGET}" \
    -Dcpu=baseline \
    "-Dversion-string=${VER_STR}" \
    "-Dlib-version-string=${LIB_VER_STR}" \
    -Demit-xcframework=false \
    -Demit-themes=false \
    --prefix "$OUT_DIR" \
    --cache-dir "${WORK_DIR}/zig-cache" \
    --system "$DEPS_DIR"
)

if [[ ! -f "$LIB_FILE" || ! -f "$HDR_FILE" ]]; then
  echo "Expected outputs missing under ${OUT_DIR}" >&2
  exit 1
fi

# Only the static archive + headers are needed for Rust linking; prune shared libs from cache.
rm -f "${OUT_DIR}"/lib/libghostty-vt.so*

printf '%s\n' "$SRC_SHA256" > "$STAMP_FILE"
echo "Cached libghostty-vt ${VERSION} at ${OUT_DIR}"
