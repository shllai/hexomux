#!/usr/bin/env bash
set -euo pipefail

# scripts/package-release.sh — Verify, optionally strip/sign, and package
# hexomux + hexomuxd into a platform release tarball:
#   hexomux-<ver>-<os>-<arch>.tar.gz
#
# Usage:
#   scripts/package-release.sh --version <ver> --os <linux|darwin> --arch <amd64|arm64> \
#     [--bin-dir target/release] [--out-dir dist] [--strip]

usage() {
  cat <<'EOF'
Usage: package-release.sh --version <ver> --os <linux|darwin> --arch <amd64|arm64> [options]

Options:
  --version <ver>   Release semver without leading 'v' (e.g. 0.1.0)
  --os <os>         Target OS: linux or darwin
  --arch <arch>     Target arch: amd64 or arm64
  --bin-dir <dir>   Directory containing built hexomux and hexomuxd binaries (default: target/release)
  --out-dir <dir>   Output directory for tarball (default: dist)
  --strip           Strip binaries before packaging (and ad-hoc codesign on darwin)
  -h, --help        Show this help
EOF
}

ver=""
os=""
arch=""
bin_dir="target/release"
out_dir="dist"
do_strip=0

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      ver="${2:-}"; shift 2 ;;
    --os)
      os="${2:-}"; shift 2 ;;
    --arch)
      arch="${2:-}"; shift 2 ;;
    --bin-dir)
      bin_dir="${2:-}"; shift 2 ;;
    --out-dir)
      out_dir="${2:-}"; shift 2 ;;
    --strip)
      do_strip=1; shift ;;
    -h|--help)
      usage; exit 0 ;;
    *)
      echo "ERROR: Unknown argument '$1'." >&2
      usage >&2
      exit 1 ;;
  esac
done

ver="${ver#v}"
if [ -z "$ver" ] || [ -z "$os" ] || [ -z "$arch" ]; then
  echo "ERROR: --version, --os, and --arch are required." >&2
  usage >&2
  exit 1
fi

case "$os" in
  linux|darwin) ;;
  *) echo "ERROR: Unsupported --os '${os}' (expected linux or darwin)." >&2; exit 1 ;;
esac

case "$arch" in
  amd64|arm64) ;;
  *) echo "ERROR: Unsupported --arch '${arch}' (expected amd64 or arm64)." >&2; exit 1 ;;
esac

for bin in hexomux hexomuxd; do
  if [ ! -x "${bin_dir}/${bin}" ]; then
    echo "ERROR: Missing executable binary '${bin_dir}/${bin}'." >&2
    exit 1
  fi
done

work_dir="$(mktemp -d "${TMPDIR:-/tmp}/hexomux-pkg.XXXXXX")"
trap 'rm -rf -- "$work_dir"' EXIT

stage_dir="${work_dir}/stage"
verify_dir="${work_dir}/verify"
mkdir -p "$stage_dir" "$verify_dir" "$out_dir"

install -m 0755 "${bin_dir}/hexomux" "${stage_dir}/hexomux"
install -m 0755 "${bin_dir}/hexomuxd" "${stage_dir}/hexomuxd"

if [ "$do_strip" -eq 1 ]; then
  strip "${stage_dir}/hexomux" "${stage_dir}/hexomuxd"
  if [ "$os" = "darwin" ]; then
    codesign --force --sign - "${stage_dir}/hexomux" "${stage_dir}/hexomuxd"
    codesign --verify --verbose "${stage_dir}/hexomux" "${stage_dir}/hexomuxd"
  fi
fi

# Verify target architecture via `file` when available.
if command -v file >/dev/null 2>&1; then
  for bin in hexomux hexomuxd; do
    file_out="$(file "${stage_dir}/${bin}")"
    echo "${file_out}"
    case "${os}:${arch}" in
      darwin:arm64)  printf '%s\n' "$file_out" | grep -qi 'arm64' || { echo "ERROR: ${bin} is not arm64 Mach-O" >&2; exit 1; } ;;
      darwin:amd64)  printf '%s\n' "$file_out" | grep -qi 'x86_64' || { echo "ERROR: ${bin} is not x86_64 Mach-O" >&2; exit 1; } ;;
      linux:arm64)   printf '%s\n' "$file_out" | grep -qiE 'aarch64|arm64' || { echo "ERROR: ${bin} is not aarch64 ELF" >&2; exit 1; } ;;
      linux:amd64)   printf '%s\n' "$file_out" | grep -qiE 'x86-64|x86_64' || { echo "ERROR: ${bin} is not x86_64 ELF" >&2; exit 1; } ;;
    esac
  done
fi

# Verify linkage hygiene (no libghostty-vt shared lib, no Homebrew dylibs on macOS).
if [ "$os" = "linux" ] && command -v ldd >/dev/null 2>&1; then
  for bin in hexomux hexomuxd; do
    if ldd "${stage_dir}/${bin}" 2>&1 | grep -q 'libghostty-vt\.so'; then
      echo "ERROR: ${bin} dynamically links libghostty-vt.so instead of static libghostty-vt.a" >&2
      ldd "${stage_dir}/${bin}" >&2
      exit 1
    fi
  done
elif [ "$os" = "darwin" ] && command -v otool >/dev/null 2>&1; then
  for bin in hexomux hexomuxd; do
    bad_libs="$(otool -L "${stage_dir}/${bin}" | tail -n +2 | awk '{print $1}' | grep -vE '^(/usr/lib/|/System/Library/)' || true)"
    if [ -n "$bad_libs" ]; then
      echo "ERROR: ${bin} links unexpected non-system dynamic libraries:" >&2
      echo "$bad_libs" >&2
      exit 1
    fi
  done
fi

host_os="$(uname -s | tr '[:upper:]' '[:lower:]')"
case "$(uname -m)" in
  x86_64|amd64)  host_arch="amd64" ;;
  aarch64|arm64) host_arch="arm64" ;;
  *)             host_arch="$(uname -m)" ;;
esac
can_exec=0
if [ "$host_os" = "$os" ] && [ "$host_arch" = "$arch" ]; then
  can_exec=1
fi

verify_version_bin() {
  local path="$1" name="$2"
  local want="${name} version v${ver}"

  if [ "$can_exec" -eq 1 ]; then
    local out_file="${work_dir}/${name}.stdout"
    local err_file="${work_dir}/${name}.stderr"

    "$path" --version >"$out_file" 2>"$err_file"
    if [ -s "$err_file" ]; then
      echo "ERROR: ${path} --version wrote to stderr:" >&2
      cat "$err_file" >&2
      exit 1
    fi
    local first_line
    first_line="$(awk 'NF { print; exit }' "$out_file")"
    if [ "$first_line" != "$want" ]; then
      echo "ERROR: ${path} --version first line was '${first_line}', expected '${want}'." >&2
      exit 1
    fi
    echo "Verified (exec): ${first_line}"
  else
    # Cross-compiled binary (e.g. darwin-arm64 built on darwin-amd64):
    # verify embedded version contract statically alongside Mach-O/linkage/codesign checks.
    local needle="version v${ver}"
    if ! strings -a "$path" | grep -Fq "$needle"; then
      echo "ERROR: Cross-compiled ${path} does not contain embedded version string '${needle}'." >&2
      exit 1
    fi
    echo "Verified (cross-compiled ${os}-${arch} on ${host_os}-${host_arch}): embedded '${needle}' + arch + linkage"
  fi
}

verify_version_bin "${stage_dir}/hexomux" "hexomux"
verify_version_bin "${stage_dir}/hexomuxd" "hexomuxd"

archive_name="hexomux-${ver}-${os}-${arch}.tar.gz"
archive_path="${out_dir}/${archive_name}"
tar -czf "$archive_path" -C "$stage_dir" hexomux hexomuxd

# Re-extract tarball and verify contents + executable --version contract.
tar -xzf "$archive_path" -C "$verify_dir"
verify_version_bin "${verify_dir}/hexomux" "hexomux"
verify_version_bin "${verify_dir}/hexomuxd" "hexomuxd"

ls -lh "$archive_path"
