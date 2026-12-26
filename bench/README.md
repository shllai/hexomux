# HexoMux Isolated Before/After Benchmark Harness (`bench/`)

Standalone, reproducible, zero-HexoKit-dependency benchmark harness for comparing:

- **Baseline A (`tmux-attach`):** `tmux 3.8a-hk8` (commit `798e2488`) — classic 1 PTY + 1 `tmux attach-session` client per live terminal.
- **Baseline B (`stream-mux`):** `tmux 3.8a-hk7` (commit `8f08bb29`) — binary multiplexed `tmux stream-mux` over a single stdin/stdout pipe.
- **Candidate C (`hexomux`, HM4):** Standalone Rust `hexomuxd` over Wire Protocol v1 (`HMXP`) Unix domain sockets (zero helper processes, zero extra viewer PTYs, direct grid decoding).

Full frozen Before baselines live in [`baselines/SUMMARY.md`](baselines/SUMMARY.md) and [`baselines/budgets.json`](baselines/budgets.json). Full alternating-order A / B / C qualification results (120 cells across `N = 1, 16, 64, 100, 256`) live in [`results/SUMMARY.md`](results/SUMMARY.md) and `results/raw/`.

## Design & Guarantees

- **Zero HexoKit Dependency & Private Sockets:** Strips all `TMUX*`, `RK_*`, `HEXOKIT_*`, and `XK_*` environment variables and allocates an isolated per-run `TMUX_TMPDIR` (`/tmp/hmb-<id>`, mode `0700`, short path safe on macOS) with `-L s -f /dev/null`.
- **Deterministic Low-Footprint Workload (`crates/hexomux-bench-workload`):** Pure-std Rust binary (`unsafe_code = "forbid"`, 0 external crates, ~1.5 MiB RSS per terminal) using identical `splitmix64` PRNG and `FNV-1a 32` checksums as `bench/harness/oracle.py`.
- **8 Deterministic Workloads** (fixed seeds from `BASE_SEED = 20260401`, fixed `80x24` default geometry, fixed offered rates):
  1. `idle` — static seeded screens + 15 Hz focused interactive echo probes.
  2. `one_active` — 1 terminal streaming at 200 lines/s among N−1 idle terminals + 15 Hz focused echo.
  3. `all_logs` — all non-focused terminals streaming 15 lines/s (~1.04 KiB/s each) + 15 Hz focused echo.
  4. `all_tui` — all N terminals redrawing full-screen colored ANSI TUIs at 4 Hz + 15 Hz focused echo on row 0.
  5. `focused_flood` — 20 Hz focused interactive typing alongside N−1 noisy flood terminals (25 lines/s + 15-line bursts every 1s).
  6. `churn` — rotating batches of `max(1, min(8, N // 8))` terminals killed, respawned with incremented incarnation, and re-attached/re-opened every 1.5s alongside 15 Hz focused echo.
  7. `resize` — all N terminals stepped through `80x24 -> 100x30 -> 64x18 -> 80x24`; each pane queries real kernel PTY dimensions via `stty size` and renders an exact full-width bordered frame verified cell-for-cell.
  8. `slow_reader` — deterministic `max(1, N // 8)` non-focused readers paused/credit-starved during steady state (testing backpressure isolation on focused echo and normal neighbors) then resumed and verified cleanly.
- **Full Screen Correctness Oracle:** `bench/harness/vt100.py` decodes every byte emitted by `tmux-attach` / `stream-mux` into per-terminal 2D grids (handling pending-wrap, DECSTBM, REP, IL/DL/SU/SD/ICH/DCH/ECH, `?1049h`, and arbitrary chunk splits) and compares decoded screens against `bench/harness/oracle.py`.
- **Hard 6-Minute Shard Wall Timeout & Zero-Leak Cleanup:** Enforces `--wall-timeout-secs 360` via `SIGALRM` + loop deadlines, tears down helper process groups (`SIGTERM` -> `SIGKILL`), kills the private tmux server, removes `TMUX_TMPDIR`, and asserts zero surviving PIDs/sockets.

## Build & Run

Build the pure-std Rust workload binary once:

```bash
cargo build --release -p hexomux-bench-workload
```

Run unit tests, cross-language Rust↔Python oracle parity tests, and deliberate fault tests (broken-screen detection + timeout cleanup):

```bash
python3 bench/test_harness.py
```

## Exact Baseline Replay Commands

Set binary paths for Baseline A (`798e2488`) and Baseline B (`8f08bb29`):

```bash
TMUX_A=/path/to/tmux-798e2488
TMUX_B=/path/to/tmux-8f08bb29
```

Fast probes (`N=1` and `N=16`):

```bash
python3 bench/run_bench.py --backend tmux-attach --tmux-bin "$TMUX_A" --commit-sha 798e2488 --scale 1  --shard all --duration-secs 6.0 --wall-timeout-secs 360 --output bench/baselines/raw/tmux-attach-n1-all.json
python3 bench/run_bench.py --backend stream-mux  --tmux-bin "$TMUX_B" --commit-sha 8f08bb29 --scale 1  --shard all --duration-secs 6.0 --wall-timeout-secs 360 --output bench/baselines/raw/stream-mux-n1-all.json
python3 bench/run_bench.py --backend tmux-attach --tmux-bin "$TMUX_A" --commit-sha 798e2488 --scale 16 --shard all --duration-secs 6.0 --wall-timeout-secs 360 --output bench/baselines/raw/tmux-attach-n16-all.json
python3 bench/run_bench.py --backend stream-mux  --tmux-bin "$TMUX_B" --commit-sha 8f08bb29 --scale 16 --shard all --duration-secs 6.0 --wall-timeout-secs 360 --output bench/baselines/raw/stream-mux-n16-all.json
```

Independently reported sharded scale cells (`N=64, 100, 256`; each shard targets ≤5 min with 6 min hard wall timeout):

```bash
for N in 64 100 256; do
  for SHARD in steady stress; do
    python3 bench/run_bench.py --backend tmux-attach --tmux-bin "$TMUX_A" --commit-sha 798e2488 --scale "$N" --shard "$SHARD" --duration-secs 6.0 --wall-timeout-secs 360 --output "bench/baselines/raw/tmux-attach-n${N}-${SHARD}.json"
    python3 bench/run_bench.py --backend stream-mux  --tmux-bin "$TMUX_B" --commit-sha 8f08bb29 --scale "$N" --shard "$SHARD" --duration-secs 6.0 --wall-timeout-secs 360 --output "bench/baselines/raw/stream-mux-n${N}-${SHARD}.json"
  done
done
```

Regenerate summary report and evaluate qualification budgets:

```bash
python3 bench/summarize.py --write-summary bench/baselines/SUMMARY.md
python3 bench/summarize.py --check-budgets --backend hexomux
```

## Running `hexomux` (Candidate C)

Build both release binaries:

```bash
cargo build --release -p hexomux-bench-workload -p hexomux-daemon --bin hexomuxd
```

Run a shard against `hexomuxd` over Protocol v1 (`HMXP`) UDS:

```bash
python3 bench/run_bench.py --backend hexomux --scale 256 --shard steady --duration-secs 6.0 --wall-timeout-secs 360 --output bench/results/raw/hexomux-n256-steady.json
python3 bench/run_bench.py --backend hexomux --scale 256 --shard stress --duration-secs 6.0 --wall-timeout-secs 360 --output bench/results/raw/hexomux-n256-stress.json
```

Regenerate the A / B / C summary report and evaluate frozen HM4 budgets:

```bash
python3 bench/summarize.py --raw-dir bench/results/raw --hardware bench/results/hardware.json --write-summary bench/results/SUMMARY.md
python3 bench/summarize.py --raw-dir bench/results/raw --check-budgets --backend hexomux
```
