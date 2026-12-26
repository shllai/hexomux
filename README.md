# hexomux

Standalone Rust terminal multiplexer with native grid streaming (`libghostty-vt`) and zero HexoKit or tmux dependency.

## Workspace Layout

- `docs/protocol-v1.md` — Frozen **Wire Protocol v1 (`HMXP`)** binary specification.
- `crates/hexomux-proto` — Zero-dependency pure-Rust implementation of Wire Protocol v1 types, framing, fragmentation/reassembly, and Unix domain socket transport.
- `crates/hexomux-daemon` — Standalone `hexomuxd` daemon owning PTYs and child processes directly on sharded `!Send` Tokio `LocalSet` workers backed by `libghostty-vt`, with atomic plain-JSON restorable terminal manifest persistence and live `GRID_SNAPSHOT` / dirty-row `GRID_UPDATE` streaming.
- `crates/hexomux` — Standalone `hexomux` CLI (`daemon`, `create`, `list`, `attach`, `detach`, `signal`, `wait`, `respawn`, `close`, `ping`).
- `crates/hexomux-oracle` — Independent headless differential test client (`hexomux-oracle`, zero daemon crate dependency) verifying screens, truecolor/BCE, wide CJK, emoji/graphemes, erase, scroll, wrap, resize, fragmentation, multi-subscriber coalescing, reconnect/resync, restart/restorable manifest, CLI lifecycle, and zero-leak teardown.
- `crates/hexomux-mock` — Golden binary fixture corpus builder/verifier, standalone multi-terminal mock server (`hexomux-mock-server`), and smoke decoder client (`hexomux-smoke-client`).
- `crates/hexomux-viewer` — Standalone desktop & headless software visual test viewer (`hexomux-viewer`) supporting offline `.hmx` fixture replay and live Unix-socket inspection with zero HexoKit or browser dependency.
- `crates/hexomux-bench-workload` — Pure-std deterministic workload generator binary used by the isolated benchmark harness.
- `bench/` — Isolated before/after benchmark harness, VT100 screen correctness oracle, deliberate fault tests, and committed Before baselines for `tmux` attach (`798e2488`) and `stream-mux` (`8f08bb29`) + frozen `HM4` qualification budgets (`bench/baselines/`).
- `fixtures/v1/` — Checked-in deterministic binary `.hmx` wire fixtures.
- `scripts/verify-headless.sh` — One-command standalone headless verification suite.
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

# Create, list, attach (Ctrl-] to detach), detach, signal, wait, respawn, close
hexomux --socket /tmp/hexomux-demo/hexomux.sock create --cols 120 --rows 40 --label role=shell
hexomux --socket /tmp/hexomux-demo/hexomux.sock list
hexomux --socket /tmp/hexomux-demo/hexomux.sock attach 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock detach 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock signal 1001 TERM
hexomux --socket /tmp/hexomux-demo/hexomux.sock wait 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock respawn 1001
hexomux --socket /tmp/hexomux-demo/hexomux.sock close 1001
```

On daemon restart, descriptors persisted in `manifest.json` are reloaded honestly as `exited(restorable)` without ever silently launching commands on boot; call `hexomux respawn <id>` to launch a fresh incarnation.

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
