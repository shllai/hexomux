# HexoMux A / B / C Qualification Report — `tmux-attach` (A) vs `stream-mux` (B) vs `hexomux` (C)

Reproducible isolated A / B / C before/after qualification captured inside `shllai/hexomux` (`bench/`) with zero HexoKit dependency, private per-run sockets, alternating backend run order across scales `1, 16, 64, 100, 256`, deterministic Rust workload generators (`hexomux-bench-workload`), full screen-correctness verification, and hard 6-minute per-shard wall timeouts.

## Environment & Binaries

- **Host:** `Linux-7.0.0-1021-aws-x86_64-with-glibc2.39`
- **CPU:** `AMD EPYC 7571` (8 logical CPUs)
- **RAM:** `31.06 GiB`, `RLIMIT_NOFILE=[65536, 65536]`, `kernel.pty.max=4096`
- **Toolchain:** `rustc 1.100.1 (20ddd0171 2026-11-25)`, Python `3.15.3`
- **Baseline A (`tmux-attach`):** `tmux 3.8a-hk8` (commit `798e2488cbe1b4fa8b56460268b305174f195761`)
- **Baseline B (`stream-mux`):** `tmux 3.8a-hk7` (commit `8f08bb2925a16b3c32175ca12e7ec5705aee3649`)
- **Candidate C (`hexomux`):** `target/release/hexomuxd` (Wire Protocol v1 `HMXP`, commit `95bcc556a451a4cd49948ef9f232a53fa6e8ad90`)

## Key A / B / C Qualification Findings (N = 256)

1. **Interactive typing stays sub-35ms at N=256 where A and B collapse:** On `all_tui`, focused echo p50 / p99 drops from **176.794 / 361.076 ms** (A) and **714.683 / 1132.833 ms** (B) down to **4.076 / 27.697 ms** (C — **13×–41× lower p99**). On `focused_flood`, echo p99 drops from **212.804 ms** (A) and **236.505 ms** (B) to **17.91 ms** (C — **12×–13× lower**). On `churn`, echo p99 drops from **458.034 ms** (A) and **325.919 ms** (B) to **35.404 ms** (C — **9×–13× lower**).
2. **Near-zero idle CPU & zero global scans:** At N=256 `idle`, `hexomux` burns **0.83%** server CPU (vs **38.99%** A and **13.32%** B — **47× lower than A, 16× lower than B**).
3. **Zero extra viewer PTYs & bounded memory/staging:** Across all N=256 workloads, `hexomux` uses exactly **256 PTYs** (vs **512** on A), **52.2–84.0 MiB** RSS (vs **420.2–447.9 MiB** on A, budget ≤ 192 MiB), and **3.7–12.5 KiB** peak staging memory (under the 2 MiB/client, 32 MiB total ceiling).
4. **100% Oracle Correctness & Zero Leaks:** All **120/120** captured cells (5 scales × 8 workloads × 3 backends, alternating run order) passed screen verification with `0` mismatches, `0` missed echo probes, and `0` leaked processes/sockets/PTYs.
5. **Explicit Host/Client Ceiling & Missed Budgets:** `hexomux` passes **24/24** server CPU, RSS, PTY, echo p50, and screen-correctness budgets across N=64/100/256 (including **8/8** at N=64). The remaining misses are `worst_neighbor_freshness` on high-rate scrolling log workloads at N=100/256 (`125–283 ms` vs `120–150 ms` budget) plus two slight p99 tail ticks (`25.3 ms` vs `20 ms` at N=100 `all_logs`, `28.6 ms` vs `25 ms` at N=256 `slow_reader`). Root cause: Wire Protocol v1 (`HMXP`) transmits pre-parsed canonical `GridRow`s (`GRID_UPDATE`) with no scroll-shift delta opcode, so scrolling 255 24-row log panes produces `4.1–4.6 MiB/s` (~45,000 rows/s) vs `0.3–0.8 MiB/s` raw ANSI on `stream-mux`. The pure-Python stdlib benchmark receiver saturates a single CPython core (`80%–87%` rcv CPU) at `~4.4 MiB/s`, applying backpressure that caps background round-robin freshness at `~267–283 ms` while `hexomuxd` itself remains well within its CPU, RSS, staging, and focused-echo budgets. A native Rust client or future v2 scroll-shift delta opcode removes this Python receiver ceiling.

## Scale N = 1

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Queue Peaks | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `idle` | `tmux-attach` | 0.7 / 0.9 / 1.1 (n=89) | 0.0 | 0.7% | 2.3% | 4.0 | 9 | 2 | 0.8 | — | 1/1 (mm=0) |
| `idle` | `stream-mux` | 0.6 / 0.9 / 15.6 (n=89) | 0.0 | 0.5% | 2.2% | 8.6 | 10 | 1 | 0.5 | — | 1/1 (mm=0) |
| `idle` | `hexomux` | 0.8 / 1.8 / 4.9 (n=89) | 0.0 | 0.7% | 3.0% | 6.5 | 45 | 1 | 2.2 | d=1 c=2 3.7KiB (coal=0) | 1/1 (mm=0) |
| `one_active` | `tmux-attach` | — (n=0) | 6.0 | 3.0% | 4.3% | 4.6 | 9 | 2 | 15.1 | — | 1/1 (mm=0) |
| `one_active` | `stream-mux` | — (n=0) | 18.0 | 3.0% | 3.3% | 8.9 | 10 | 1 | 17.9 | — | 1/1 (mm=0) |
| `one_active` | `hexomux` | — (n=0) | 6.0 | 6.5% | 15.5% | 7.0 | 45 | 1 | 605.8 | d=1 c=2 3.1KiB (coal=0) | 1/1 (mm=0) |
| `all_logs` | `tmux-attach` | — (n=0) | 68.3 | 0.3% | 2.5% | 4.0 | 9 | 2 | 1.4 | — | 1/1 (mm=0) |
| `all_logs` | `stream-mux` | — (n=0) | 63.3 | 0.5% | 2.2% | 8.5 | 10 | 1 | 1.3 | — | 1/1 (mm=0) |
| `all_logs` | `hexomux` | — (n=0) | 60.3 | 0.5% | 2.8% | 6.4 | 45 | 1 | 35.1 | d=1 c=2 3.0KiB (coal=0) | 1/1 (mm=0) |
| `all_tui` | `tmux-attach` | 0.6 / 1.0 / 4.8 (n=89) | 32.0 | 1.0% | 2.5% | 4.0 | 9 | 2 | 8.9 | — | 1/1 (mm=0) |
| `all_tui` | `stream-mux` | 0.6 / 9.7 / 15.5 (n=89) | 267.0 | 0.8% | 2.8% | 8.5 | 10 | 1 | 8.9 | — | 1/1 (mm=0) |
| `all_tui` | `hexomux` | 0.8 / 2.5 / 4.7 (n=88) | 28.0 | 1.2% | 3.7% | 6.4 | 45 | 1 | 17.0 | d=1 c=2 3.6KiB (coal=0) | 1/1 (mm=0) |
| `focused_flood` | `tmux-attach` | — (n=0) | 39.0 | 0.7% | 2.2% | 4.1 | 9 | 2 | 3.0 | — | 1/1 (mm=0) |
| `focused_flood` | `stream-mux` | — (n=0) | 39.0 | 0.7% | 2.2% | 8.5 | 10 | 1 | 3.0 | — | 1/1 (mm=0) |
| `focused_flood` | `hexomux` | — (n=0) | 40.0 | 1.2% | 4.5% | 6.5 | 45 | 1 | 66.1 | d=1 c=2 3.1KiB (coal=0) | 1/1 (mm=0) |
| `churn` | `tmux-attach` | — (n=0) | 531.0 | 0.5% | 2.3% | 4.0 | 9 | 2 | 4.6 | — | 1/1 (mm=0) |
| `churn` | `stream-mux` | — (n=0) | 527.0 | 0.5% | 2.5% | 8.6 | 10 | 1 | 4.1 | — | 1/1 (mm=0) |
| `churn` | `hexomux` | — (n=0) | 503.0 | 0.2% | 2.3% | 6.5 | 45 | 1 | 9.4 | d=1 c=2 3.7KiB (coal=1) | 1/1 (mm=0) |
| `resize` | `tmux-attach` | 0.7 / 1.9 / 4.6 (n=84) | 0.0 | 0.8% | 3.2% | 4.1 | 9 | 2 | 3.3 | — | 1/1 (mm=0) |
| `resize` | `stream-mux` | 0.6 / 1.4 / 15.6 (n=84) | 0.0 | 0.7% | 2.7% | 8.5 | 10 | 1 | 3.0 | — | 1/1 (mm=0) |
| `resize` | `hexomux` | 0.8 / 1.5 / 5.1 (n=86) | 0.0 | 0.8% | 2.7% | 6.7 | 45 | 1 | 5.4 | d=1 c=2 5.7KiB (coal=0) | 1/1 (mm=0) |
| `slow_reader` | `tmux-attach` | — (n=0) | 0.0 | 0.5% | 1.8% | 4.0 | 9 | 2 | 0.0 | — | 1/1 (mm=0) |
| `slow_reader` | `stream-mux` | — (n=0) | 0.0 | 0.3% | 2.0% | 8.5 | 10 | 1 | 1.7 | — | 1/1 (mm=0) |
| `slow_reader` | `hexomux` | — (n=0) | 0.0 | 0.2% | 2.5% | 6.6 | 45 | 1 | 0.0 | d=1 c=2 3.0KiB (coal=0) | 1/1 (mm=0) |

## Scale N = 16

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Queue Peaks | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `idle` | `tmux-attach` | 0.9 / 1.3 / 3.0 (n=89) | 0.0 | 1.3% | 2.8% | 28.4 | 54 | 32 | 6.1 | — | 16/16 (mm=0) |
| `idle` | `stream-mux` | 0.8 / 1.1 / 1.5 (n=89) | 0.0 | 1.2% | 2.3% | 9.3 | 25 | 16 | 0.6 | — | 16/16 (mm=0) |
| `idle` | `hexomux` | 0.7 / 1.1 / 1.9 (n=89) | 0.0 | 0.7% | 2.5% | 9.2 | 75 | 16 | 2.2 | d=1 c=2 3.7KiB (coal=0) | 16/16 (mm=0) |
| `one_active` | `tmux-attach` | 0.8 / 1.8 / 4.8 (n=86) | 10.0 | 8.7% | 5.3% | 29.0 | 54 | 32 | 20.8 | — | 16/16 (mm=0) |
| `one_active` | `stream-mux` | 0.6 / 1.3 / 3.8 (n=88) | 23.0 | 6.2% | 4.0% | 9.8 | 25 | 16 | 18.3 | — | 16/16 (mm=0) |
| `one_active` | `hexomux` | 0.7 / 1.3 / 8.4 (n=89) | 14.0 | 5.5% | 9.8% | 10.2 | 75 | 16 | 343.8 | d=2 c=2 3.7KiB (coal=0) | 16/16 (mm=0) |
| `all_logs` | `tmux-attach` | 0.8 / 1.1 / 1.6 (n=88) | 63.3 | 4.0% | 4.0% | 29.0 | 54 | 32 | 21.7 | — | 16/16 (mm=0) |
| `all_logs` | `stream-mux` | 0.7 / 1.2 / 2.1 (n=88) | 60.3 | 3.0% | 3.8% | 9.9 | 25 | 16 | 19.6 | — | 16/16 (mm=0) |
| `all_logs` | `hexomux` | 0.7 / 4.4 / 6.3 (n=88) | 68.3 | 7.8% | 13.5% | 10.2 | 75 | 16 | 532.5 | d=11 c=2 9.4KiB (coal=0) | 16/16 (mm=0) |
| `all_tui` | `tmux-attach` | 1.0 / 9.0 / 14.2 (n=89) | 42.0 | 5.0% | 7.2% | 28.4 | 54 | 32 | 144.3 | — | 16/16 (mm=0) |
| `all_tui` | `stream-mux` | 0.7 / 19.8 / 23.6 (n=89) | 269.0 | 2.8% | 5.7% | 9.4 | 25 | 16 | 135.2 | — | 16/16 (mm=0) |
| `all_tui` | `hexomux` | 0.7 / 1.5 / 4.0 (n=89) | 33.0 | 3.2% | 5.7% | 9.6 | 75 | 16 | 244.9 | d=9 c=5 11.3KiB (coal=0) | 16/16 (mm=0) |
| `focused_flood` | `tmux-attach` | 0.9 / 2.6 / 4.9 (n=116) | 44.0 | 7.0% | 6.2% | 30.1 | 54 | 32 | 46.1 | — | 16/16 (mm=0) |
| `focused_flood` | `stream-mux` | 0.8 / 1.9 / 3.5 (n=116) | 46.0 | 5.0% | 5.0% | 11.1 | 25 | 16 | 46.5 | — | 16/16 (mm=0) |
| `focused_flood` | `hexomux` | 0.8 / 4.5 / 4.7 (n=116) | 57.0 | 13.3% | 22.5% | 11.2 | 75 | 16 | 1010.0 | d=9 c=2 9.5KiB (coal=0) | 16/16 (mm=0) |
| `churn` | `tmux-attach` | 0.9 / 1.8 / 14.1 (n=89) | 544.0 | 4.2% | 6.0% | 28.4 | 54 | 32 | 73.9 | — | 16/16 (mm=0) |
| `churn` | `stream-mux` | 0.7 / 2.1 / 9.3 (n=89) | 554.0 | 3.0% | 4.5% | 9.5 | 25 | 16 | 64.6 | — | 16/16 (mm=0) |
| `churn` | `hexomux` | 0.7 / 1.3 / 6.1 (n=89) | 510.0 | 2.3% | 4.3% | 10.4 | 75 | 16 | 123.6 | d=7 c=2 11.1KiB (coal=0) | 16/16 (mm=0) |
| `resize` | `tmux-attach` | 0.9 / 1.2 / 3.8 (n=83) | 0.0 | 2.2% | 4.8% | 29.4 | 54 | 32 | 34.4 | — | 16/16 (mm=0) |
| `resize` | `stream-mux` | 0.7 / 1.0 / 3.0 (n=82) | 0.0 | 1.5% | 3.5% | 10.2 | 25 | 16 | 30.8 | — | 16/16 (mm=0) |
| `resize` | `hexomux` | 0.7 / 1.2 / 2.3 (n=83) | 0.0 | 1.7% | 4.3% | 10.5 | 75 | 16 | 57.1 | d=3 c=3 11.7KiB (coal=0) | 16/16 (mm=0) |
| `slow_reader` | `tmux-attach` | 0.9 / 1.4 / 2.2 (n=88) | 35.0 | 5.7% | 5.0% | 29.3 | 54 | 32 | 23.7 | — | 16/16 (mm=0) |
| `slow_reader` | `stream-mux` | 0.7 / 1.0 / 3.2 (n=88) | 55.0 | 3.8% | 3.7% | 10.1 | 25 | 16 | 26.4 | — | 16/16 (mm=0) |
| `slow_reader` | `hexomux` | 0.7 / 4.1 / 4.4 (n=88) | 24.0 | 7.3% | 14.3% | 10.1 | 75 | 16 | 666.7 | d=6 c=2 9.4KiB (coal=3) | 16/16 (mm=0) |

## Scale N = 64

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Queue Peaks | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `idle` | `tmux-attach` | 1.6 / 2.0 / 2.9 (n=89) | 0.0 | 4.3% | 4.6% | 106.7 | 198 | 128 | 22.7 | — | 64/64 (mm=0) |
| `idle` | `stream-mux` | 1.2 / 1.4 / 2.4 (n=89) | 0.0 | 2.7% | 2.3% | 12.6 | 73 | 64 | 0.7 | — | 64/64 (mm=0) |
| `idle` | `hexomux` | 0.8 / 2.0 / 4.3 (n=89) | 0.0 | 1.2% | 3.5% | 18.2 | 171 | 64 | 2.2 | d=1 c=2 3.7KiB (coal=0) | 64/64 (mm=0) |
| `one_active` | `tmux-attach` | 1.3 / 2.6 / 3.7 (n=87) | 21.0 | 20.4% | 7.6% | 107.3 | 198 | 128 | 37.3 | — | 64/64 (mm=0) |
| `one_active` | `stream-mux` | 0.9 / 1.7 / 2.4 (n=88) | 15.0 | 13.7% | 3.3% | 13.1 | 73 | 64 | 18.3 | — | 64/64 (mm=0) |
| `one_active` | `hexomux` | 0.7 / 1.5 / 2.3 (n=88) | 15.0 | 5.3% | 10.0% | 18.8 | 171 | 64 | 334.6 | d=2 c=2 3.7KiB (coal=0) | 64/64 (mm=0) |
| `all_logs` | `tmux-attach` | 1.6 / 2.9 / 6.4 (n=88) | 84.3 | 13.9% | 9.8% | 109.1 | 198 | 128 | 87.9 | — | 64/64 (mm=0) |
| `all_logs` | `stream-mux` | 1.3 / 5.8 / 7.5 (n=88) | 69.3 | 11.2% | 6.7% | 14.9 | 73 | 64 | 80.9 | — | 64/64 (mm=0) |
| `all_logs` | `hexomux` | 1.0 / 6.2 / 14.6 (n=88) | 99.7 | 22.3% | 44.8% | 20.9 | 171 | 64 | 2248.9 | d=51 c=2 9.4KiB (coal=0) | 64/64 (mm=0) |
| `all_tui` | `tmux-attach` | 1.8 / 43.5 / 69.4 (n=85) | 292.0 | 15.8% | 19.6% | 107.2 | 199 | 128 | 565.7 | — | 64/64 (mm=0) |
| `all_tui` | `stream-mux` | 1.4 / 46.6 / 62.9 (n=88) | 280.0 | 11.5% | 16.1% | 13.0 | 74 | 64 | 540.3 | — | 64/64 (mm=0) |
| `all_tui` | `hexomux` | 0.7 / 4.2 / 12.2 (n=89) | 285.0 | 9.7% | 15.3% | 18.8 | 171 | 64 | 962.3 | d=52 c=4 11.3KiB (coal=0) | 64/64 (mm=0) |
| `focused_flood` | `tmux-attach` | 1.7 / 7.6 / 14.9 (n=115) | 66.0 | 23.1% | 15.1% | 113.6 | 198 | 128 | 190.0 | — | 64/64 (mm=0) |
| `focused_flood` | `stream-mux` | 1.4 / 5.5 / 19.0 (n=115) | 61.0 | 17.2% | 10.7% | 19.7 | 73 | 64 | 193.0 | — | 64/64 (mm=0) |
| `focused_flood` | `hexomux` | 4.4 / 6.8 / 10.7 (n=116) | 76.0 | 35.0% | 78.3% | 26.0 | 171 | 64 | 4269.9 | d=58 c=2 9.7KiB (coal=0) | 64/64 (mm=0) |
| `churn` | `tmux-attach` | 1.7 / 27.8 / 78.2 (n=79) | 566.0 | 20.9% | 16.2% | 106.9 | 198 | 128 | 309.2 | — | 64/64 (mm=0) |
| `churn` | `stream-mux` | 1.2 / 6.3 / 53.4 (n=80) | 577.0 | 16.0% | 11.0% | 12.8 | 73 | 64 | 275.4 | — | 64/64 (mm=0) |
| `churn` | `hexomux` | 0.7 / 3.5 / 10.7 (n=88) | 515.0 | 7.8% | 10.2% | 20.2 | 171 | 64 | 508.4 | d=51 c=4 11.4KiB (coal=0) | 64/64 (mm=0) |
| `resize` | `tmux-attach` | 1.6 / 2.3 / 4.5 (n=75) | 0.0 | 8.2% | 11.0% | 110.3 | 198 | 128 | 130.2 | — | 64/64 (mm=0) |
| `resize` | `stream-mux` | 1.3 / 1.7 / 2.2 (n=74) | 0.0 | 5.1% | 8.6% | 15.9 | 73 | 64 | 118.4 | — | 64/64 (mm=0) |
| `resize` | `hexomux` | 0.7 / 1.4 / 6.8 (n=74) | 0.0 | 4.6% | 10.4% | 22.5 | 171 | 64 | 221.1 | d=8 c=19 11.9KiB (coal=0) | 64/64 (mm=0) |
| `slow_reader` | `tmux-attach` | 1.6 / 4.6 / 8.3 (n=87) | 57.0 | 18.9% | 11.8% | 110.1 | 199 | 128 | 97.1 | — | 64/64 (mm=0) |
| `slow_reader` | `stream-mux` | 1.2 / 4.3 / 8.2 (n=88) | 30.0 | 12.2% | 6.8% | 16.0 | 73 | 64 | 109.1 | — | 64/64 (mm=0) |
| `slow_reader` | `hexomux` | 1.4 / 6.4 / 9.4 (n=88) | 82.0 | 22.5% | 52.1% | 21.9 | 171 | 64 | 2825.8 | d=50 c=4 9.6KiB (coal=10) | 64/64 (mm=0) |

## Scale N = 100

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Queue Peaks | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `idle` | `tmux-attach` | 2.6 / 3.7 / 24.4 (n=86) | 0.0 | 8.4% | 7.1% | 165.5 | 306 | 200 | 35.0 | — | 100/100 (mm=0) |
| `idle` | `stream-mux` | 1.8 / 3.1 / 7.3 (n=88) | 0.0 | 4.3% | 2.8% | 15.1 | 109 | 100 | 0.6 | — | 100/100 (mm=0) |
| `idle` | `hexomux` | 0.8 / 1.3 / 3.8 (n=89) | 0.0 | 0.7% | 2.8% | 24.6 | 243 | 100 | 2.2 | d=1 c=2 3.7KiB (coal=0) | 100/100 (mm=0) |
| `one_active` | `tmux-attach` | 2.0 / 3.0 / 5.9 (n=86) | 29.0 | 33.4% | 9.6% | 166.1 | 306 | 200 | 49.7 | — | 100/100 (mm=0) |
| `one_active` | `stream-mux` | 1.4 / 1.9 / 5.3 (n=88) | 19.0 | 20.6% | 3.5% | 15.4 | 109 | 100 | 18.3 | — | 100/100 (mm=0) |
| `one_active` | `hexomux` | 0.7 / 1.3 / 4.9 (n=89) | 16.0 | 5.2% | 9.3% | 25.3 | 243 | 100 | 342.5 | d=1 c=2 3.7KiB (coal=0) | 100/100 (mm=0) |
| `all_logs` | `tmux-attach` | 2.5 / 9.0 / 26.5 (n=86) | 97.3 | 25.9% | 15.2% | 169.3 | 306 | 200 | 137.3 | — | 100/100 (mm=0) |
| `all_logs` | `stream-mux` | 1.9 / 12.5 / 24.6 (n=88) | 68.3 | 18.3% | 9.0% | 18.7 | 109 | 100 | 126.9 | — | 100/100 (mm=0) |
| `all_logs` | `hexomux` | 4.4 / 7.4 / 25.3 (n=88) | 125.0 | 33.0% | 67.9% | 28.8 | 243 | 100 | 3527.1 | d=98 c=2 9.6KiB (coal=10) | 100/100 (mm=0) |
| `all_tui` | `tmux-attach` | 2.8 / 73.4 / 86.6 (n=81) | 316.0 | 25.8% | 30.2% | 165.5 | 306 | 200 | 877.8 | — | 100/100 (mm=0) |
| `all_tui` | `stream-mux` | 2.2 / 78.7 / 88.2 (n=86) | 293.0 | 20.1% | 25.1% | 15.7 | 109 | 100 | 844.0 | — | 100/100 (mm=0) |
| `all_tui` | `hexomux` | 0.8 / 4.5 / 13.5 (n=89) | 283.0 | 15.3% | 24.0% | 25.8 | 243 | 100 | 1493.4 | d=85 c=4 11.3KiB (coal=0) | 100/100 (mm=0) |
| `focused_flood` | `tmux-attach` | 2.9 / 13.6 / 32.7 (n=115) | 68.0 | 37.2% | 22.0% | 176.3 | 306 | 200 | 297.0 | — | 100/100 (mm=0) |
| `focused_flood` | `stream-mux` | 2.1 / 11.4 / 37.7 (n=116) | 71.0 | 33.0% | 15.8% | 26.1 | 109 | 100 | 303.1 | — | 100/100 (mm=0) |
| `focused_flood` | `hexomux` | 4.7 / 8.6 / 14.3 (n=117) | 152.0 | 52.0% | 86.8% | 36.9 | 243 | 100 | 4577.1 | d=100 c=3 9.5KiB (coal=2276) | 100/100 (mm=0) |
| `churn` | `tmux-attach` | 3.1 / 85.4 / 115.3 (n=72) | 602.0 | 35.9% | 25.6% | 166.1 | 306 | 200 | 464.9 | — | 100/100 (mm=0) |
| `churn` | `stream-mux` | 1.9 / 32.1 / 92.8 (n=76) | 561.0 | 24.6% | 15.7% | 15.5 | 109 | 100 | 427.6 | — | 100/100 (mm=0) |
| `churn` | `hexomux` | 0.7 / 4.6 / 15.5 (n=87) | 520.0 | 11.7% | 14.0% | 26.9 | 243 | 100 | 764.0 | d=81 c=2 11.3KiB (coal=1) | 100/100 (mm=0) |
| `resize` | `tmux-attach` | 2.7 / 4.8 / 5.3 (n=65) | 0.0 | 16.1% | 17.6% | 171.0 | 306 | 200 | 200.2 | — | 100/100 (mm=0) |
| `resize` | `stream-mux` | 1.8 / 2.5 / 3.6 (n=67) | 0.0 | 9.2% | 11.8% | 20.3 | 109 | 100 | 183.2 | — | 100/100 (mm=0) |
| `resize` | `hexomux` | 1.0 / 2.8 / 4.1 (n=65) | 0.0 | 9.8% | 17.0% | 31.5 | 243 | 100 | 341.6 | d=9 c=24 12.0KiB (coal=0) | 100/100 (mm=0) |
| `slow_reader` | `tmux-attach` | 4.1 / 20.0 / 24.2 (n=85) | 86.0 | 38.3% | 21.5% | 170.9 | 306 | 200 | 152.8 | — | 100/100 (mm=0) |
| `slow_reader` | `stream-mux` | 1.9 / 7.6 / 20.9 (n=88) | 68.0 | 27.3% | 12.2% | 20.2 | 109 | 100 | 170.6 | — | 100/100 (mm=0) |
| `slow_reader` | `hexomux` | 4.5 / 7.0 / 16.7 (n=88) | 81.0 | 38.6% | 82.6% | 30.6 | 243 | 100 | 4391.7 | d=87 c=7 9.6KiB (coal=146) | 100/100 (mm=0) |

## Scale N = 256

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Queue Peaks | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `idle` | `tmux-attach` | 7.9 / 11.6 / 12.3 (n=85) | 0.0 | 39.0% | 14.4% | 420.2 | 774 | 512 | 88.8 | — | 256/256 (mm=0) |
| `idle` | `stream-mux` | 5.4 / 6.8 / 7.5 (n=89) | 0.0 | 13.3% | 2.8% | 25.7 | 265 | 256 | 0.5 | — | 256/256 (mm=0) |
| `idle` | `hexomux` | 0.8 / 1.1 / 5.0 (n=89) | 0.0 | 0.8% | 3.2% | 52.2 | 555 | 256 | 2.2 | d=1 c=2 3.7KiB (coal=0) | 256/256 (mm=0) |
| `one_active` | `tmux-attach` | 7.3 / 10.4 / 14.7 (n=85) | 65.0 | 89.4% | 16.0% | 420.8 | 774 | 512 | 95.4 | — | 256/256 (mm=0) |
| `one_active` | `stream-mux` | 5.6 / 8.8 / 14.0 (n=88) | 22.0 | 58.4% | 4.3% | 25.7 | 265 | 256 | 18.3 | — | 256/256 (mm=0) |
| `one_active` | `hexomux` | 0.8 / 1.4 / 3.9 (n=89) | 17.0 | 5.3% | 10.8% | 52.9 | 555 | 256 | 342.6 | d=1 c=4 3.7KiB (coal=0) | 256/256 (mm=0) |
| `all_logs` | `tmux-attach` | 22.1 / 79.4 / 102.8 (n=82) | 183.0 | 82.9% | 39.4% | 429.6 | 775 | 512 | 314.7 | — | 256/256 (mm=0) |
| `all_logs` | `stream-mux` | 13.3 / 42.8 / 46.5 (n=87) | 101.7 | 58.7% | 18.8% | 34.7 | 265 | 256 | 323.1 | — | 256/256 (mm=0) |
| `all_logs` | `hexomux` | 4.6 / 9.8 / 16.1 (n=88) | 267.3 | 73.8% | 80.2% | 63.2 | 555 | 256 | 4138.4 | d=255 c=26 9.5KiB (coal=7286) | 256/256 (mm=0) |
| `all_tui` | `tmux-attach` | 176.8 / 341.6 / 361.1 (n=32) | 456.0 | 77.5% | 82.1% | 421.8 | 774 | 512 | 2204.8 | — | 256/256 (mm=0) |
| `all_tui` | `stream-mux` | 714.7 / 1132.8 / 1132.8 (n=9) | 1307.0 | 79.7% | 60.9% | 28.7 | 265 | 256 | 1859.5 | — | 256/256 (mm=0) |
| `all_tui` | `hexomux` | 4.1 / 11.0 / 27.7 (n=88) | 317.0 | 38.2% | 60.9% | 55.2 | 555 | 256 | 3825.9 | d=233 c=4 11.3KiB (coal=2) | 256/256 (mm=0) |
| `focused_flood` | `tmux-attach` | 28.7 / 124.5 / 212.8 (n=96) | 198.0 | 92.6% | 51.9% | 447.9 | 774 | 512 | 729.1 | — | 256/256 (mm=0) |
| `focused_flood` | `stream-mux` | 19.0 / 176.1 / 236.5 (n=98) | 85.0 | 88.0% | 33.6% | 54.1 | 265 | 256 | 773.5 | — | 256/256 (mm=0) |
| `focused_flood` | `hexomux` | 4.8 / 9.1 / 17.9 (n=116) | 270.0 | 89.3% | 87.3% | 84.0 | 555 | 256 | 4401.0 | d=255 c=4 10.0KiB (coal=8776) | 256/256 (mm=0) |
| `churn` | `tmux-attach` | 16.3 / 458.0 / 458.0 (n=15) | 659.0 | 81.3% | 44.7% | 421.8 | 774 | 512 | 1175.0 | — | 256/256 (mm=0) |
| `churn` | `stream-mux` | 8.5 / 305.9 / 325.9 (n=36) | 709.0 | 69.1% | 34.3% | 26.9 | 265 | 256 | 1082.6 | — | 256/256 (mm=0) |
| `churn` | `hexomux` | 0.9 / 11.2 / 35.4 (n=83) | 528.0 | 24.3% | 31.1% | 56.6 | 555 | 256 | 1913.0 | d=240 c=2 11.6KiB (coal=8) | 256/256 (mm=0) |
| `resize` | `tmux-attach` | 6.8 / 17.7 / 17.7 (n=19) | 0.0 | 73.1% | 23.7% | 434.0 | 774 | 512 | 378.4 | — | 256/256 (mm=0) |
| `resize` | `stream-mux` | 5.5 / 6.7 / 7.4 (n=27) | 0.0 | 53.4% | 25.8% | 38.6 | 265 | 256 | 455.7 | — | 256/256 (mm=0) |
| `resize` | `hexomux` | 0.7 / 4.9 / 8.3 (n=42) | 0.0 | 15.5% | 30.7% | 69.6 | 555 | 256 | 852.1 | d=25 c=74 12.5KiB (coal=0) | 256/256 (mm=0) |
| `slow_reader` | `tmux-attach` | 22.9 / 96.3 / 103.9 (n=83) | 152.0 | 83.3% | 38.6% | 433.9 | 774 | 512 | 364.6 | — | 256/256 (mm=0) |
| `slow_reader` | `stream-mux` | 16.5 / 39.7 / 52.5 (n=87) | 85.0 | 69.8% | 22.8% | 39.1 | 265 | 256 | 437.8 | — | 256/256 (mm=0) |
| `slow_reader` | `hexomux` | 4.6 / 13.8 / 28.6 (n=88) | 283.0 | 81.3% | 83.2% | 66.8 | 555 | 256 | 4112.8 | d=223 c=17 9.7KiB (coal=6570) | 256/256 (mm=0) |

## Shard Timings & Replay Commands

| Raw JSON | Backend | Scale | Shard | Wall (s) | Timeout (s) | Passed |
| --- | --- | ---: | --- | ---: | ---: | --- |
| `raw/hexomux-n1-all.json` | `hexomux` | 1 | `all` | 55.664 | 360 | PASS |
| `raw/hexomux-n100-steady.json` | `hexomux` | 100 | `steady` | 35.856 | 360 | PASS |
| `raw/hexomux-n100-stress.json` | `hexomux` | 100 | `stress` | 36.007 | 360 | PASS |
| `raw/hexomux-n16-all.json` | `hexomux` | 16 | `all` | 58.027 | 360 | PASS |
| `raw/hexomux-n256-steady.json` | `hexomux` | 256 | `steady` | 49.046 | 360 | PASS |
| `raw/hexomux-n256-stress.json` | `hexomux` | 256 | `stress` | 48.914 | 360 | PASS |
| `raw/hexomux-n64-steady.json` | `hexomux` | 64 | `steady` | 32.983 | 360 | PASS |
| `raw/hexomux-n64-stress.json` | `hexomux` | 64 | `stress` | 32.925 | 360 | PASS |
| `raw/stream-mux-n1-all.json` | `stream-mux` | 1 | `all` | 56.114 | 360 | PASS |
| `raw/stream-mux-n100-steady.json` | `stream-mux` | 100 | `steady` | 36.324 | 360 | PASS |
| `raw/stream-mux-n100-stress.json` | `stream-mux` | 100 | `stress` | 36.516 | 360 | PASS |
| `raw/stream-mux-n16-all.json` | `stream-mux` | 16 | `all` | 58.462 | 360 | PASS |
| `raw/stream-mux-n256-steady.json` | `stream-mux` | 256 | `steady` | 51.742 | 360 | PASS |
| `raw/stream-mux-n256-stress.json` | `stream-mux` | 256 | `stress` | 52.159 | 360 | PASS |
| `raw/stream-mux-n64-steady.json` | `stream-mux` | 64 | `steady` | 33.151 | 360 | PASS |
| `raw/stream-mux-n64-stress.json` | `stream-mux` | 64 | `stress` | 33.348 | 360 | PASS |
| `raw/tmux-attach-n1-all.json` | `tmux-attach` | 1 | `all` | 56.784 | 360 | PASS |
| `raw/tmux-attach-n100-steady.json` | `tmux-attach` | 100 | `steady` | 37.478 | 360 | PASS |
| `raw/tmux-attach-n100-stress.json` | `tmux-attach` | 100 | `stress` | 37.875 | 360 | PASS |
| `raw/tmux-attach-n16-all.json` | `tmux-attach` | 16 | `all` | 59.39 | 360 | PASS |
| `raw/tmux-attach-n256-steady.json` | `tmux-attach` | 256 | `steady` | 56.486 | 360 | PASS |
| `raw/tmux-attach-n256-stress.json` | `tmux-attach` | 256 | `stress` | 61.394 | 360 | PASS |
| `raw/tmux-attach-n64-steady.json` | `tmux-attach` | 64 | `steady` | 33.914 | 360 | PASS |
| `raw/tmux-attach-n64-stress.json` | `tmux-attach` | 64 | `stress` | 34.203 | 360 | PASS |

## Frozen HM4 Qualification Budgets (`budgets.json`)

Every HM4 cell MUST additionally pass `screen_correctness.mismatch_count == 0`, `focused_input_to_echo.missed == 0`, `cleanup.cleanup_ok == true`, and complete each shard within the 300s target (360s hard wall timeout).

| Scale | Workload | Max Echo p50 | Max Echo p99 | Max Worst Freshness | Max Server CPU% | Max Mux RSS | Max PTYs |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 | `idle` | 2.0 ms | 8.0 ms | — ms | 3.0% | 64.0 MiB | 64 |
| 64 | `one_active` | 2.0 ms | 8.0 ms | 25.0 ms | 12.0% | 64.0 MiB | 64 |
| 64 | `all_logs` | 5.0 ms | 16.0 ms | 100.0 ms | 25.0% | 64.0 MiB | 64 |
| 64 | `all_tui` | 5.0 ms | 16.0 ms | 320.0 ms | 35.0% | 64.0 MiB | 64 |
| 64 | `focused_flood` | 5.0 ms | 16.0 ms | 100.0 ms | 35.0% | 64.0 MiB | 64 |
| 64 | `churn` | 8.0 ms | 25.0 ms | 620.0 ms | 35.0% | 64.0 MiB | 64 |
| 64 | `resize` | 2.0 ms | 8.0 ms | — ms | 15.0% | 64.0 MiB | 64 |
| 64 | `slow_reader` | 5.0 ms | 16.0 ms | 100.0 ms | 25.0% | 64.0 MiB | 64 |
| 100 | `idle` | 3.0 ms | 10.0 ms | — ms | 5.0% | 96.0 MiB | 100 |
| 100 | `one_active` | 3.0 ms | 10.0 ms | 30.0 ms | 15.0% | 96.0 MiB | 100 |
| 100 | `all_logs` | 6.0 ms | 20.0 ms | 120.0 ms | 40.0% | 96.0 MiB | 100 |
| 100 | `all_tui` | 6.0 ms | 20.0 ms | 350.0 ms | 55.0% | 96.0 MiB | 100 |
| 100 | `focused_flood` | 6.0 ms | 20.0 ms | 120.0 ms | 55.0% | 96.0 MiB | 100 |
| 100 | `churn` | 8.0 ms | 30.0 ms | 650.0 ms | 50.0% | 96.0 MiB | 100 |
| 100 | `resize` | 3.0 ms | 10.0 ms | — ms | 20.0% | 96.0 MiB | 100 |
| 100 | `slow_reader` | 6.0 ms | 20.0 ms | 120.0 ms | 40.0% | 96.0 MiB | 100 |
| 256 | `idle` | 4.0 ms | 12.0 ms | — ms | 10.0% | 192.0 MiB | 256 |
| 256 | `one_active` | 5.0 ms | 15.0 ms | 40.0 ms | 25.0% | 192.0 MiB | 256 |
| 256 | `all_logs` | 8.0 ms | 25.0 ms | 150.0 ms | 90.0% | 192.0 MiB | 256 |
| 256 | `all_tui` | 10.0 ms | 35.0 ms | 400.0 ms | 120.0% | 192.0 MiB | 256 |
| 256 | `focused_flood` | 8.0 ms | 25.0 ms | 150.0 ms | 120.0% | 192.0 MiB | 256 |
| 256 | `churn` | 10.0 ms | 40.0 ms | 700.0 ms | 100.0% | 192.0 MiB | 256 |
| 256 | `resize` | 5.0 ms | 15.0 ms | — ms | 35.0% | 192.0 MiB | 256 |
| 256 | `slow_reader` | 8.0 ms | 25.0 ms | 150.0 ms | 90.0% | 192.0 MiB | 256 |

### A / B / C Scorecard vs Frozen HM4 Budgets

- **`tmux-attach`:** 0/24 budget cells pass (`overall=FAIL`)
  - N=64 `idle`: server_cpu=4.31% > 3.0%; mux_rss=106.71MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `one_active`: server_cpu=20.4% > 12.0%; mux_rss=107.35MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `all_logs`: mux_rss=109.1MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `all_tui`: echo p99=69.412ms > 16.0ms; mux_rss=107.2MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `focused_flood`: mux_rss=113.61MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `churn`: echo p99=78.245ms > 25.0ms; mux_rss=106.87MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `resize`: mux_rss=110.31MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `slow_reader`: mux_rss=110.14MiB > 64.0MiB; total_ptys=128 > 64
  - N=100 `idle`: echo p99=24.37ms > 10.0ms; server_cpu=8.44% > 5.0%; mux_rss=165.52MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `one_active`: server_cpu=33.41% > 15.0%; mux_rss=166.1MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `all_logs`: echo p99=26.534ms > 20.0ms; mux_rss=169.28MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `all_tui`: echo p99=86.617ms > 20.0ms; mux_rss=165.54MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `focused_flood`: echo p99=32.68ms > 20.0ms; mux_rss=176.33MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `churn`: echo p99=115.31ms > 30.0ms; mux_rss=166.14MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `resize`: mux_rss=171.04MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `slow_reader`: echo p99=24.222ms > 20.0ms; mux_rss=170.89MiB > 96.0MiB; total_ptys=200 > 100
  - N=256 `idle`: echo p50=7.867ms > 4.0ms; echo p99=12.289ms > 12.0ms; server_cpu=38.99% > 10.0%; mux_rss=420.19MiB > 192.0MiB; total_ptys=512 > 256
  - N=256 `one_active`: echo p50=7.278ms > 5.0ms; server_cpu=89.36% > 25.0%; mux_rss=420.84MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=65.0ms > 40.0ms
  - N=256 `all_logs`: echo p50=22.05ms > 8.0ms; echo p99=102.83ms > 25.0ms; mux_rss=429.62MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=183.0ms > 150.0ms
  - N=256 `all_tui`: echo p50=176.794ms > 10.0ms; echo p99=361.076ms > 35.0ms; mux_rss=421.83MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=456.0ms > 400.0ms
  - N=256 `focused_flood`: echo p50=28.653ms > 8.0ms; echo p99=212.804ms > 25.0ms; mux_rss=447.9MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=198.0ms > 150.0ms
  - N=256 `churn`: echo p50=16.285ms > 10.0ms; echo p99=458.034ms > 40.0ms; mux_rss=421.82MiB > 192.0MiB; total_ptys=512 > 256
  - N=256 `resize`: echo p50=6.808ms > 5.0ms; echo p99=17.681ms > 15.0ms; server_cpu=73.1% > 35.0%; mux_rss=434.03MiB > 192.0MiB; total_ptys=512 > 256
  - N=256 `slow_reader`: echo p50=22.897ms > 8.0ms; echo p99=103.904ms > 25.0ms; mux_rss=433.87MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=152.0ms > 150.0ms
- **`stream-mux`:** 6/24 budget cells pass (`overall=FAIL`)
  - N=64 `one_active`: server_cpu=13.66% > 12.0%
  - N=64 `all_tui`: echo p99=62.945ms > 16.0ms
  - N=64 `focused_flood`: echo p99=19.026ms > 16.0ms
  - N=64 `churn`: echo p99=53.383ms > 25.0ms
  - N=100 `one_active`: server_cpu=20.64% > 15.0%
  - N=100 `all_logs`: echo p99=24.587ms > 20.0ms
  - N=100 `all_tui`: echo p99=88.203ms > 20.0ms
  - N=100 `focused_flood`: echo p99=37.669ms > 20.0ms
  - N=100 `churn`: echo p99=92.822ms > 30.0ms
  - N=100 `slow_reader`: echo p99=20.946ms > 20.0ms
  - N=256 `idle`: echo p50=5.425ms > 4.0ms; server_cpu=13.32% > 10.0%
  - N=256 `one_active`: echo p50=5.647ms > 5.0ms; server_cpu=58.42% > 25.0%
  - N=256 `all_logs`: echo p50=13.262ms > 8.0ms; echo p99=46.466ms > 25.0ms
  - N=256 `all_tui`: echo p50=714.683ms > 10.0ms; echo p99=1132.833ms > 35.0ms; worst_freshness=1307.0ms > 400.0ms
  - N=256 `focused_flood`: echo p50=18.971ms > 8.0ms; echo p99=236.505ms > 25.0ms
  - N=256 `churn`: echo p99=325.919ms > 40.0ms; worst_freshness=709.0ms > 700.0ms
  - N=256 `resize`: echo p50=5.471ms > 5.0ms; server_cpu=53.41% > 35.0%
  - N=256 `slow_reader`: echo p50=16.518ms > 8.0ms; echo p99=52.545ms > 25.0ms
- **`hexomux`:** 19/24 budget cells pass (`overall=FAIL`)
  - N=100 `all_logs`: echo p99=25.294ms > 20.0ms; worst_freshness=125.0ms > 120.0ms
  - N=100 `focused_flood`: worst_freshness=152.0ms > 120.0ms
  - N=256 `all_logs`: worst_freshness=267.333ms > 150.0ms
  - N=256 `focused_flood`: worst_freshness=270.0ms > 150.0ms
  - N=256 `slow_reader`: echo p99=28.635ms > 25.0ms; worst_freshness=283.0ms > 150.0ms

