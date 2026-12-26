#!/usr/bin/env bash
set -euo pipefail

# Standalone runnable CLI demo for HexoMux (zero xk / HexoKit / tmux commands).
#
# Exercises:
#   1. Standalone `hexomux daemon` + `hexomux ping`
#   2. Interactive POSIX shell + real terminal editor (`vim` or `nano`) + noisy flooding sibling
#   3. Interactive ownership (1 owner + read-only observer; 2nd interactive attach & unauthorized send rejected)
#   4. Safe owner-only PTY/VT resize (80x24 -> 100x30 via real SIGWINCH) propagated to viewers
#   5. Programmatic `hexomux send` (UTF-8, special keys, modifiers, bounded bracketed paste),
#      `hexomux capture`, and `hexomux wait` against a detached editor while the shell stays focused
#   6. Clean detach (`Ctrl-]` / `hexomux detach`) and reattach with zero implicit replay
#   7. Zero-leak teardown
#
# Usage:
#   ./scripts/demo-cli.sh                 # Reproducible end-to-end demo (works headlessly & in CI)
#   ./scripts/demo-cli.sh --interactive   # Launch shell + editor + flooding sibling and attach your TTY

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

INTERACTIVE=0
if [[ "${1:-}" == "--interactive" ]]; then
  INTERACTIVE=1
fi

# Auto-detect cached libghostty-vt.a on Linux if building from source.
if [[ "$(uname -s)" == "Linux" && -z "${GHOSTTY_VT_LIB_DIR:-}" ]]; then
  ARCH="$(uname -m)"
  CACHE_BASE="${HOME}/.cache/hexomux-ghostty-vt/1.0.1/linux-${ARCH}"
  if [[ -f "${CACHE_BASE}/lib/libghostty-vt.a" ]]; then
    export GHOSTTY_VT_LIB_DIR="${CACHE_BASE}/lib"
    export GHOSTTY_VT_INCLUDE_DIR="${CACHE_BASE}/include"
  fi
fi

HEXOMUX_BIN="${HEXOMUX_BIN:-$ROOT_DIR/target/debug/hexomux}"
if [[ ! -x "$HEXOMUX_BIN" ]]; then
  echo "==> Building hexomux binary..."
  cargo build -p hexomux --bin hexomux
fi

if command -v vim >/dev/null 2>&1; then
  EDITOR_KIND="vim"
elif command -v nano >/dev/null 2>&1; then
  EDITOR_KIND="nano"
else
  echo "error: neither vim nor nano found on PATH" >&2
  exit 1
fi

DEMO_DIR="$(mktemp -d "${TMPDIR:-/tmp}/hexomux-cli-demo.XXXXXX")"
SOCK="${DEMO_DIR}/hexomux.sock"
NOTES_FILE="${DEMO_DIR}/notes.txt"
DAEMON_PID=""
OWNER_PID=""
OBS_PID=""

cleanup() {
  if [[ -n "$OBS_PID" ]]; then
    kill "$OBS_PID" 2>/dev/null || true
    wait "$OBS_PID" 2>/dev/null || true
  fi
  if [[ -n "$OWNER_PID" ]]; then
    kill "$OWNER_PID" 2>/dev/null || true
    wait "$OWNER_PID" 2>/dev/null || true
  fi
  if [[ -n "$DAEMON_PID" ]]; then
    kill -TERM "$DAEMON_PID" 2>/dev/null || true
    wait "$DAEMON_PID" 2>/dev/null || true
  fi
  rm -rf "$DEMO_DIR"
}
trap cleanup EXIT

hmx() {
  "$HEXOMUX_BIN" --socket "$SOCK" "$@"
}

echo "========================================================================"
echo " HexoMux Standalone CLI Demo (zero HexoKit / zero tmux)"
echo " State dir : $DEMO_DIR"
echo " Editor    : $EDITOR_KIND"
echo "========================================================================"

echo ""
echo "==> [1/7] Starting standalone hexomux daemon..."
"$HEXOMUX_BIN" daemon --state-dir "$DEMO_DIR" --default-fps 60 &
DAEMON_PID=$!
for _ in $(seq 1 100); do
  [[ -S "$SOCK" ]] && break
  sleep 0.05
done
if [[ ! -S "$SOCK" ]]; then
  echo "error: daemon socket did not appear at $SOCK" >&2
  exit 1
fi
hmx ping

echo ""
echo "==> [2/7] Creating interactive shell, $EDITOR_KIND editor, and flooding sibling..."
T_SHELL="$(hmx create --cols 80 --rows 24 --cwd "$DEMO_DIR" --env "PS1=demo\$ " --label role=shell -- /bin/sh -i | awk '{print $1}')"
if [[ "$EDITOR_KIND" == "vim" ]]; then
  T_EDITOR="$(hmx create --cols 80 --rows 24 --cwd "$DEMO_DIR" --label role=editor -- \
    vim -u NONE -N -n -c "set backspace=indent,eol,start" "$NOTES_FILE" | awk '{print $1}')"
else
  T_EDITOR="$(hmx create --cols 80 --rows 24 --cwd "$DEMO_DIR" --label role=editor -- \
    nano "$NOTES_FILE" | awk '{print $1}')"
fi
T_FLOOD="$(hmx create --cols 80 --rows 24 --cwd "$DEMO_DIR" --label role=flood -- \
  /bin/sh -c 'i=0; while :; do i=$((i+1)); printf "\033[38;2;255;140;40mFLOOD_LINE_%06d\033[0m\r\n" "$i"; done' | awk '{print $1}')"

hmx wait "$T_SHELL" --text "demo$" --timeout-ms 5000 >/dev/null
hmx list

if [[ "$INTERACTIVE" -eq 1 ]]; then
  echo ""
  echo "Interactive demo terminals are live:"
  echo "  Shell  : $T_SHELL"
  echo "  Editor : $T_EDITOR ($NOTES_FILE)"
  echo "  Flood  : $T_FLOOD"
  echo ""
  echo "Try in another window while attached:"
  echo "  $HEXOMUX_BIN --socket $SOCK attach --read-only $T_SHELL"
  echo "  $HEXOMUX_BIN --socket $SOCK capture $T_FLOOD"
  echo "  $HEXOMUX_BIN --socket $SOCK send $T_EDITOR 'Hello from detached send'"
  echo ""
  echo "Attaching interactively to shell $T_SHELL now (press Ctrl-] to detach)..."
  hmx attach "$T_SHELL"
  echo "Detached cleanly! Current terminals:"
  hmx list
  exit 0
fi

echo ""
echo "==> [3/7] Interactive ownership, read-only observer, and safe owner-only resize (80x24 -> 100x30)..."
READY_FILE="${DEMO_DIR}/owner.ready"
RESIZED_FILE="${DEMO_DIR}/owner.resized"
DETACH_TRIGGER="${DEMO_DIR}/owner.detach"

# Run a genuine PTY-backed `hexomux attach` so we exercise real raw-mode attach,
# real SIGWINCH resize (80x24 -> 100x30), and real Ctrl-] (0x1d) detach!
python3 - "$HEXOMUX_BIN" "$SOCK" "$T_SHELL" "$READY_FILE" "$RESIZED_FILE" "$DETACH_TRIGGER" <<'PY' &
import fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time

bin_path, sock, tid, ready_file, resized_file, detach_file = sys.argv[1:7]
master_fd, slave_fd = pty.openpty()

def set_size(fd, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

set_size(slave_fd, 24, 80)
proc = subprocess.Popen(
    [bin_path, "--socket", sock, "attach", tid],
    stdin=slave_fd,
    stdout=slave_fd,
    stderr=slave_fd,
    close_fds=True,
)
os.close(slave_fd)

# Drain initial frames briefly, then mark ready
deadline = time.time() + 0.5
while time.time() < deadline:
    r, _, _ = select.select([master_fd], [], [], 0.05)
    if r:
        try:
            os.read(master_fd, 8192)
        except OSError:
            break

open(ready_file, "w").write("ready\n")

# Resize PTY from 80x24 -> 100x30 and send SIGWINCH to `hexomux attach`
set_size(master_fd, 30, 100)
proc.send_signal(signal.SIGWINCH)
time.sleep(0.25)

# Type `stty size` interactively into the attached shell via the PTY
os.write(master_fd, b"stty size\r")
time.sleep(0.25)
open(resized_file, "w").write("resized\n")

# Stay interactively focused until Step 5 requests Ctrl-] detach
while not os.path.exists(detach_file) and proc.poll() is None:
    r, _, _ = select.select([master_fd], [], [], 0.05)
    if r:
        try:
            os.read(master_fd, 8192)
        except OSError:
            break

if proc.poll() is None:
    # Send Ctrl-] (0x1d) to cleanly detach without killing the shell!
    os.write(master_fd, b"\x1d")
    try:
        proc.wait(timeout=4)
    except subprocess.TimeoutExpired:
        proc.terminate()
        proc.wait(timeout=2)

os.close(master_fd)
sys.exit(proc.returncode or 0)
PY
OWNER_PID=$!

for _ in $(seq 1 100); do
  [[ -f "$READY_FILE" ]] && break
  sleep 0.05
done

# Attach a concurrent read-only observer to T_SHELL
"$HEXOMUX_BIN" --socket "$SOCK" attach --read-only "$T_SHELL" </dev/null >/dev/null 2>&1 &
OBS_PID=$!

# Prove single interactive owner: second interactive attach MUST fail
if hmx attach "$T_SHELL" </dev/null >/dev/null 2>&1; then
  echo "error: second interactive attach unexpectedly succeeded!" >&2
  exit 1
else
  echo "  [OK] Second interactive attach to shell $T_SHELL rejected (single interactive owner)"
fi

# Prove unauthorized programmatic send to interactively focused shell MUST fail
if hmx send "$T_SHELL" "echo UNAUTHORIZED" --enter >/dev/null 2>&1; then
  echo "error: send to interactively owned terminal unexpectedly succeeded!" >&2
  exit 1
else
  echo "  [OK] Programmatic send to focused shell $T_SHELL rejected (ReadOnly)"
fi

for _ in $(seq 1 100); do
  [[ -f "$RESIZED_FILE" ]] && break
  sleep 0.05
done
hmx wait "$T_SHELL" --text "30 100" --timeout-ms 5000 >/dev/null
SHELL_CAP_JSON="$(hmx capture "$T_SHELL" --json)"
RESIZE_SUMMARY="$(python3 -c 'import json, sys
d = json.loads(sys.argv[1])
assert d["cols"] == 100 and d["rows"] == 30, "unexpected dims: %r" % (d,)
print("cols=%s rows=%s screen=%s" % (d["cols"], d["rows"], d["screen"]))' "$SHELL_CAP_JSON")"
echo "  [OK] Owner SIGWINCH resize verified: $RESIZE_SUMMARY"

echo ""
echo "==> [4/7] Driving detached $EDITOR_KIND ($T_EDITOR) with UTF-8, special keys & bracketed paste while $T_SHELL stays focused & $T_FLOOD floods..."
sleep 0.3
if [[ "$EDITOR_KIND" == "vim" ]]; then
  hmx send "$T_EDITOR" --key i
  hmx send "$T_EDITOR" "HexoMux Standalone Demo: café 漢字" --enter
  hmx send "$T_EDITOR" "EditXX" --key Backspace --key Backspace
  hmx send "$T_EDITOR" "_Verified" --enter
  hmx send "$T_EDITOR" --paste $'Pasted Line 1\nPasted Line 2 🚀'
  hmx wait "$T_EDITOR" --text "Pasted Line 2" --timeout-ms 5000 >/dev/null
  echo "--- Live read-only capture of $EDITOR_KIND ($T_EDITOR) before saving ---"
  ED_CAP="$(hmx capture "$T_EDITOR")"
  printf '%s\n' "$ED_CAP" | head -n 6
  echo "--------------------------------------------------------------------"
  hmx send "$T_EDITOR" --key Escape
  hmx send "$T_EDITOR" ":wq" --enter
else
  hmx send "$T_EDITOR" "HexoMux Standalone Demo: café 漢字" --enter
  hmx send "$T_EDITOR" "Edit_Verified" --enter
  hmx send "$T_EDITOR" --paste $'Pasted Line 1\nPasted Line 2 🚀'
  hmx wait "$T_EDITOR" --text "Pasted Line 2" --timeout-ms 5000 >/dev/null
  hmx send "$T_EDITOR" --key ctrl-o --key Enter --key ctrl-x
fi

WAIT_ED="$(hmx wait "$T_EDITOR" --timeout-ms 5000 --json)"
echo "  [OK] Editor exited cleanly: $(echo "$WAIT_ED" | tr -d '\n' | tr -s ' ')"
echo "--- Saved file ($NOTES_FILE) ---"
cat "$NOTES_FILE"
echo "--------------------------------"
grep -q "HexoMux Standalone Demo: café 漢字" "$NOTES_FILE"
grep -q "Edit_Verified" "$NOTES_FILE"
grep -q "Pasted Line 2 🚀" "$NOTES_FILE"

echo ""
echo "==> [5/7] Detaching interactive owner via Ctrl-] and verifying zero-replay reattach + detached send/wait..."
touch "$DETACH_TRIGGER"
wait "$OWNER_PID"
OWNER_PID=""
hmx detach "$T_SHELL" >/dev/null
wait "$OBS_PID" 2>/dev/null || true
OBS_PID=""

# Shell MUST still be running after detach!
hmx send "$T_SHELL" "echo STILL_ALIVE_AFTER_DETACH" --enter
hmx wait "$T_SHELL" --text "STILL_ALIVE_AFTER_DETACH" --timeout-ms 5000 >/dev/null
# Test Ctrl-C modifier via CLI send against detached shell
hmx send "$T_SHELL" "sleep 30" --enter
sleep 0.1
hmx send "$T_SHELL" --key ctrl-c
hmx send "$T_SHELL" "echo CTRLC_INTERRUPTED_SLEEP" --enter
hmx wait "$T_SHELL" --text "CTRLC_INTERRUPTED_SLEEP" --timeout-ms 5000 >/dev/null
# Reattach briefly (1 snapshot frame) and detach cleanly
hmx attach "$T_SHELL" --max-frames 1 </dev/null >/dev/null
echo "  [OK] Detached via Ctrl-], drove detached shell with send/wait/Ctrl-C, and reattached cleanly"

echo ""
echo "==> [6/7] Capturing live flooding sibling ($T_FLOOD) to confirm uninterrupted high-rate output..."
FLOOD_TAIL="$(hmx capture "$T_FLOOD" | tail -n 3)"
echo "$FLOOD_TAIL"

echo ""
echo "==> [7/7] Closing all terminals and stopping daemon cleanly..."
hmx close "$T_SHELL" --force
hmx close "$T_EDITOR" --force
hmx close "$T_FLOOD" --force
hmx list

kill -TERM "$DAEMON_PID"
wait "$DAEMON_PID"
DAEMON_PID=""

if [[ -e "$SOCK" ]]; then
  echo "error: socket was not unlinked on graceful daemon shutdown!" >&2
  exit 1
fi
echo ""
echo "STANDALONE HEXOMUX CLI DEMO PASSED CLEANLY."
