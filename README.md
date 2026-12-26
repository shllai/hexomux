# hexomux

Standalone Rust terminal multiplexer with native grid streaming (`libghostty-vt`) and zero HexoKit or tmux dependency.

## Workspace Layout

- `docs/protocol-v1.md` — Frozen **Wire Protocol v1 (`HMXP`)** binary specification.
- `crates/hexomux-proto` — Zero-dependency pure-Rust implementation of Wire Protocol v1 types, framing, fragmentation/reassembly, and Unix domain socket transport.
- `crates/hexomux-daemon` — Standalone `hexomuxd` daemon owning PTYs and child processes directly on sharded `!Send` Tokio `LocalSet` workers backed by `libghostty-vt`, with atomic plain-JSON restorable terminal manifest persistence and live `GRID_SNAPSHOT` / dirty-row `GRID_UPDATE` streaming.
- `crates/hexomux` — Standalone `hexomux` CLI (`daemon`, `create`, `list`, `attach`, `detach`, `send`, `capture`, `signal`, `wait`, `respawn`, `close`, `ping`).
- `crates/hexomux-oracle` — Independent headless differential test client (`hexomux-oracle`, zero daemon crate dependency) verifying screens, truecolor/BCE, wide CJK, emoji/graphemes, erase, scroll, wrap, resize, fragmentation, multi-subscriber coalescing, reconnect/resync, restart/restorable manifest, CLI lifecycle, interactive shell + editor input, ownership/observer rejection, stale-incarnation respawn/close races, safe resize propagation, and zero-leak teardown.
- `crates/hexomux-mock` — Golden binary fixture corpus builder/verifier, standalone multi-terminal mock server (`hexomux-mock-server`), and smoke decoder client (`hexomux-smoke-client`).
- `crates/hexomux-viewer` — Standalone desktop & headless software visual test viewer (`hexomux-viewer`) supporting offline `.hmx` fixture replay and live Unix-socket inspection with zero HexoKit or browser dependency.
- `fixtures/v1/` — Checked-in deterministic binary `.hmx` wire fixtures.
- `scripts/verify-headless.sh` — One-command standalone headless verification suite.
- `scripts/demo-cli.sh` & `docs/cli-demo.md` — Standalone runnable CLI demo (interactive shell + `vim`/`nano`, paste, resize, flooding sibling, detach/reattach — zero HexoKit/tmux).
- `scripts/build-ghostty-vt-linux.sh` — Linux helper to build and cache the pinned `libghostty-vt` 1.0.1 static archive using Zig 0.17.x (macOS links the official prebuilt XCFramework automatically).

## Quickstart

### One-Command Headless Verification

On macOS, `libghostty-vt` links the official prebuilt XCFramework automatically. On Linux, either put Zig 0.17.x on `PATH` or build/cache `libghostty-vt.a` once with `./scripts/build-ghostty-vt-linux.sh`:

```bash
./scripts/verify-headless.sh
```

### Using `hexomuxd` and `hexomux` CLI

```bash
# Start the standalone daemon
hexomux daemon --state-dir /tmp/hexomux-demo

# Create, list, interactive attach (Ctrl-] to detach), and read-only observer attach
hexomux --socket /tmp/hexomux-demo/hexomux.sock create --cols 120 --rows 40 --label role=shell
hexomux --socket /tmp/hexomux-demo/hexomux.sock list
hexomux --socket /tmp/hexomux-demo/hexomux.sock attach 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock attach --read-only 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock detach 1001

# Programmatic control against detached terminals (even while another terminal stays focused)
hexomux --socket /tmp/hexomux-demo/hexomux.sock send 1001 "echo hello 世界" --enter
hexomux --socket /tmp/hexomux-demo/hexomux.sock send 1001 --key ctrl-c
hexomux --socket /tmp/hexomux-demo/hexomux.sock send 1001 --paste $'line1\nline2'
hexomux --socket /tmp/hexomux-demo/hexomux.sock wait 1001 --text "hello 世界" --timeout-ms 5000
hexomux --socket /tmp/hexomux-demo/hexomux.sock capture 1001 --json

# Lifecycle control
hexomux --socket /tmp/hexomux-demo/hexomux.sock signal 1001 TERM
hexomux --socket /tmp/hexomux-demo/hexomux.sock wait 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock respawn 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock close 1001
```

Each terminal permits at most **one active interactive owner** and unlimited **read-only observers**. Only the active interactive owner may resize the PTY/VT grid, and every input/resize dispatch rechecks `(terminal_id, incarnation, state, ownership)` with zero wrong-terminal delivery and zero implicit replay on reconnect.

On daemon restart, descriptors persisted in `manifest.json` are reloaded honestly as `exited(restorable)` without ever silently launching commands on boot; call `hexomux respawn <id>` to launch a fresh incarnation.

### Standalone Runnable CLI Demo

Run the reproducible end-to-end demo (interactive shell + `vim`/`nano`, UTF-8, special keys, bounded bracketed paste, owner-only `SIGWINCH` resize, flooding sibling, detach/reattach — zero HexoKit or tmux):

```bash
./scripts/demo-cli.sh                # Automated end-to-end demo
./scripts/demo-cli.sh --interactive  # Interactive TTY session (Ctrl-] to detach)
```

See [`docs/cli-demo.md`](docs/cli-demo.md) for the full step-by-step walkthrough and sample output.

## Standalone Visual Test Viewer (`hexomux-viewer`)

Replay any golden v1 `.hmx` fixture offline in a standalone desktop window (no server required):

```bash
cargo run -p hexomux-viewer --bin hexomux-viewer -- \
  --fixture fixtures/v1/interleaved_streams_and_fragmentation.hmx
```

Connect live to a running `hexomux` or `hexomux-mock-server` Unix domain socket:

```bash
cargo run -p hexomux-viewer --bin hexomux-viewer -- \
  --socket /tmp/hexomux-demo/hexomux.sock
```

Render headless PNG screenshots of all golden fixtures (for CI / visual truth inspection without a display):

```bash
cargo run -p hexomux-viewer --bin hexomux-viewer -- \
  --fixture fixtures/v1 --headless --dirty-overlay --width-overlay --out-dir /tmp/hexomux-shots
```

Interactive inspector controls: `Space` play/pause, `Left`/`Right` (or `,`/`.`) step frames, `Home`/`End` jump, `D` dirty-row highlight, `W` wide CJK/spacer/grapheme/wrap overlay, `S` DEC 2026 synchronized-output redraw gate, `M` multi-terminal tiled vs single view, `I` inspector panel, `Tab` cycle terminal, `PgUp`/`PgDn` tile pages, `+/-` scale, `P` save PNG, `T` live keyboard input mode (`Esc` exits).
