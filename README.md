# hexomux

Standalone Rust terminal multiplexer with native grid streaming and zero HexoKit dependency.

## Workspace Layout

- `docs/protocol-v1.md` — Frozen **Wire Protocol v1 (`HMXP`)** binary specification.
- `crates/hexomux-proto` — Zero-dependency pure-Rust implementation of Wire Protocol v1 types, framing, fragmentation/reassembly, and Unix domain socket transport.
- `crates/hexomux-mock` — Golden binary fixture corpus builder/verifier, standalone multi-terminal mock server (`hexomux-mock-server`), and smoke decoder client (`hexomux-smoke-client`).
- `crates/hexomux-viewer` — Standalone desktop & headless software visual test viewer (`hexomux-viewer`) supporting offline `.hmx` fixture replay and live Unix-socket inspection with zero HexoKit or browser dependency.
- `fixtures/v1/` — Checked-in deterministic binary `.hmx` wire fixtures covering normal/alternate screens, truecolor, wide CJK, emoji/graphemes, soft wraps, cursor shapes, and interleaved fragmented streams.

## Quickstart

Run the full test suite (round-trip encode/decode, framing limits, unknown-version rejection, fixture verification, and 1/16/64/100/256-terminal UDS streaming):

```bash
cargo test --workspace
```

Run the standalone mock server streaming 256 synthetic terminals over a local Unix domain socket and verify it with the smoke decoder client:

```bash
# Terminal 1: start standalone v1 mock server
cargo run -p hexomux-mock --bin hexomux-mock-server -- \
  --socket /tmp/hexomux-mock.sock --terminals 256 --fps 30

# Terminal 2: run standalone smoke decoder client
cargo run -p hexomux-mock --bin hexomux-smoke-client -- \
  --socket /tmp/hexomux-mock.sock --frames 300
```

Regenerate the deterministic golden fixtures (verified byte-for-byte in `cargo test`):

```bash
cargo run -p hexomux-mock --bin gen-fixtures
```

## Standalone Visual Test Viewer (`hexomux-viewer`)

Replay any golden v1 `.hmx` fixture offline in a standalone desktop window (no server required):

```bash
cargo run -p hexomux-viewer --bin hexomux-viewer -- \
  --fixture fixtures/v1/interleaved_streams_and_fragmentation.hmx
```

Connect live to a running `hexomux` or `hexomux-mock-server` Unix domain socket:

```bash
cargo run -p hexomux-viewer --bin hexomux-viewer -- \
  --socket /tmp/hexomux-mock.sock
```

Render headless PNG screenshots of all golden fixtures (for CI / visual truth inspection without a display):

```bash
cargo run -p hexomux-viewer --bin hexomux-viewer -- \
  --fixture fixtures/v1 --headless --dirty-overlay --width-overlay --out-dir /tmp/hexomux-shots
```

Interactive inspector controls: `Space` play/pause, `Left`/`Right` (or `,`/`.`) step frames, `Home`/`End` jump, `D` dirty-row highlight, `W` wide CJK/spacer/grapheme/wrap overlay, `S` DEC 2026 synchronized-output redraw gate, `M` multi-terminal tiled vs single view, `I` inspector panel, `Tab` cycle terminal, `PgUp`/`PgDn` tile pages, `+/-` scale, `P` save PNG, `T` live keyboard input mode (`Esc` exits).
