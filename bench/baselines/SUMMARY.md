# HexoMux Before Baselines — `tmux-attach` (A) vs `stream-mux` (B)

Reproducible isolated Before baselines captured inside `shllai/hexomux` (`bench/`) with zero HexoKit dependency, private per-run `TMUX_TMPDIR` sockets, deterministic Rust workload generators (`hexomux-bench-workload`), full VT100 screen-correctness verification, and hard 6-minute per-shard wall timeouts.

## Environment & Binaries

- **Host:** `Linux-7.0.0-1021-aws-x86_64-with-glibc2.39`
- **CPU:** `AMD EPYC 7571` (8 logical CPUs)
- **RAM:** `31.06 GiB`, `RLIMIT_NOFILE=[65536, 65536]`, `kernel.pty.max=4096`
- **Toolchain:** `rustc 1.100.1 (20ddd0171 2026-11-25)`, Python `3.15.3`
- **Baseline A (`tmux-attach`):** `tmux 3.8a-hk8` (commit `798e2488cbe1b4fa8b56460268b305174f195761`)
- **Baseline B (`stream-mux`):** `tmux 3.8a-hk7` (commit `8f08bb2925a16b3c32175ca12e7ec5705aee3649`)

## Key Baseline Findings (Why HexoMux Exists)

1. **Interactive latency collapses at 256 terminals on BOTH baselines:** On `focused_flood`, focused input-to-echo p99 reaches **308.497 ms** (A) and **276.767 ms** (B). On `all_tui`, echo p99 hits **351.239 ms** (A) and **537.366 ms** (B, p50 = 498.466 ms) due to single-threaded tmux server saturation + single-pipe Head-of-Line blocking.
2. **Server CPU hits a single-core wall at N=256:** Even at `idle`, `tmux-attach` burns **45.11%** server CPU (`stream-mux`: 13.15%). Under `focused_flood`, BOTH saturate a full CPU core (**89.35%** A, **87.8%** B).
3. **`stream-mux` solves the PTY & RSS explosion of classic `tmux-attach`, but not single-threaded VT/HoL bottlenecks:** At N=256 `idle`, `stream-mux` cuts mux RSS from **420.15 MiB** to **25.73 MiB** (16× reduction) and halves PTYs from **512** to **256**.
4. **100% Oracle Verification:** All 80 captured cells (5 scales × 8 workloads × 2 baselines) passed full VT100 screen-correctness verification with `0` mismatches and `0` leaked processes/sockets/PTYs.

## Scale N = 1

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `idle` | `tmux-attach` | 0.6 / 1.2 / 3.3 (n=89) | 0.0 | 0.3% | 2.8% | 4.0 | 9 | 2 | 0.8 | 1/1 (mm=0) |
| `idle` | `stream-mux` | 0.6 / 0.9 / 14.7 (n=89) | 0.0 | 0.7% | 2.5% | 8.6 | 10 | 1 | 0.5 | 1/1 (mm=0) |
| `one_active` | `tmux-attach` | — (n=0) | 7.0 | 3.8% | 5.3% | 4.6 | 9 | 2 | 15.1 | 1/1 (mm=0) |
| `one_active` | `stream-mux` | — (n=0) | 19.0 | 3.7% | 4.3% | 9.2 | 10 | 1 | 17.9 | 1/1 (mm=0) |
| `all_logs` | `tmux-attach` | — (n=0) | 60.3 | 0.5% | 2.8% | 4.0 | 9 | 2 | 1.4 | 1/1 (mm=0) |
| `all_logs` | `stream-mux` | — (n=0) | 56.3 | 0.5% | 2.7% | 8.6 | 10 | 1 | 1.3 | 1/1 (mm=0) |
| `all_tui` | `tmux-attach` | 0.7 / 1.0 / 1.7 (n=89) | 25.0 | 0.7% | 2.8% | 4.0 | 9 | 2 | 9.3 | 1/1 (mm=0) |
| `all_tui` | `stream-mux` | 0.6 / 12.6 / 16.2 (n=88) | 265.0 | 0.7% | 2.7% | 8.6 | 10 | 1 | 8.6 | 1/1 (mm=0) |
| `focused_flood` | `tmux-attach` | — (n=0) | 41.0 | 0.8% | 3.0% | 4.1 | 9 | 2 | 3.0 | 1/1 (mm=0) |
| `focused_flood` | `stream-mux` | — (n=0) | 39.0 | 0.8% | 2.7% | 8.7 | 10 | 1 | 3.0 | 1/1 (mm=0) |
| `churn` | `tmux-attach` | — (n=0) | 534.0 | 0.5% | 2.5% | 4.0 | 9 | 2 | 4.6 | 1/1 (mm=0) |
| `churn` | `stream-mux` | — (n=0) | 528.0 | 0.5% | 2.7% | 8.6 | 10 | 1 | 4.1 | 1/1 (mm=0) |
| `resize` | `tmux-attach` | 0.7 / 1.1 / 1.4 (n=85) | 0.0 | 0.8% | 2.8% | 4.1 | 9 | 2 | 3.3 | 1/1 (mm=0) |
| `resize` | `stream-mux` | 0.6 / 1.7 / 14.9 (n=86) | 0.0 | 0.7% | 2.3% | 8.8 | 10 | 1 | 3.1 | 1/1 (mm=0) |
| `slow_reader` | `tmux-attach` | — (n=0) | 0.0 | 0.5% | 1.8% | 4.0 | 9 | 2 | 0.0 | 1/1 (mm=0) |
| `slow_reader` | `stream-mux` | — (n=0) | 0.0 | 0.7% | 2.3% | 8.7 | 10 | 1 | 1.7 | 1/1 (mm=0) |

## Scale N = 16

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `idle` | `tmux-attach` | 0.9 / 1.1 / 1.3 (n=89) | 0.0 | 1.3% | 3.0% | 28.4 | 54 | 32 | 6.1 | 16/16 (mm=0) |
| `idle` | `stream-mux` | 0.7 / 1.0 / 2.0 (n=90) | 0.0 | 1.0% | 2.2% | 9.7 | 25 | 16 | 0.6 | 16/16 (mm=0) |
| `one_active` | `tmux-attach` | 0.9 / 2.2 / 6.7 (n=86) | 18.0 | 8.3% | 6.0% | 29.0 | 54 | 32 | 20.8 | 16/16 (mm=0) |
| `one_active` | `stream-mux` | 0.6 / 1.0 / 1.7 (n=88) | 19.0 | 5.5% | 3.7% | 10.1 | 25 | 16 | 18.4 | 16/16 (mm=0) |
| `all_logs` | `tmux-attach` | 0.8 / 1.3 / 8.9 (n=88) | 71.3 | 4.5% | 4.3% | 29.0 | 54 | 32 | 21.7 | 16/16 (mm=0) |
| `all_logs` | `stream-mux` | 0.7 / 1.1 / 2.0 (n=88) | 61.3 | 3.0% | 3.2% | 10.1 | 26 | 16 | 19.6 | 16/16 (mm=0) |
| `all_tui` | `tmux-attach` | 0.9 / 2.8 / 12.7 (n=89) | 264.0 | 4.8% | 6.7% | 28.4 | 54 | 32 | 141.5 | 16/16 (mm=0) |
| `all_tui` | `stream-mux` | 0.8 / 17.3 / 28.3 (n=89) | 279.0 | 3.3% | 6.7% | 9.6 | 25 | 16 | 134.5 | 16/16 (mm=0) |
| `focused_flood` | `tmux-attach` | 0.8 / 2.2 / 3.1 (n=115) | 45.0 | 6.5% | 5.3% | 30.1 | 54 | 32 | 46.1 | 16/16 (mm=0) |
| `focused_flood` | `stream-mux` | 0.7 / 1.6 / 4.2 (n=116) | 46.0 | 5.3% | 4.8% | 11.2 | 25 | 16 | 46.5 | 16/16 (mm=0) |
| `churn` | `tmux-attach` | 0.9 / 1.7 / 8.9 (n=89) | 546.0 | 4.5% | 6.2% | 28.5 | 55 | 32 | 73.9 | 16/16 (mm=0) |
| `churn` | `stream-mux` | 0.7 / 1.4 / 4.3 (n=89) | 564.0 | 3.0% | 4.7% | 9.7 | 25 | 16 | 62.8 | 16/16 (mm=0) |
| `resize` | `tmux-attach` | 0.9 / 1.3 / 5.0 (n=83) | 0.0 | 2.2% | 4.8% | 29.4 | 54 | 32 | 34.4 | 16/16 (mm=0) |
| `resize` | `stream-mux` | 0.8 / 1.3 / 4.7 (n=83) | 0.0 | 1.5% | 4.0% | 10.4 | 25 | 16 | 30.7 | 16/16 (mm=0) |
| `slow_reader` | `tmux-attach` | 0.9 / 1.8 / 3.6 (n=88) | 31.0 | 5.5% | 4.7% | 29.3 | 54 | 32 | 23.7 | 16/16 (mm=0) |
| `slow_reader` | `stream-mux` | 0.7 / 1.7 / 5.8 (n=88) | 31.0 | 4.2% | 4.2% | 10.4 | 25 | 16 | 26.4 | 16/16 (mm=0) |

## Scale N = 64

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `idle` | `tmux-attach` | 1.6 / 2.3 / 3.0 (n=88) | 0.0 | 5.0% | 5.5% | 106.7 | 198 | 128 | 22.7 | 64/64 (mm=0) |
| `idle` | `stream-mux` | 1.2 / 1.7 / 2.0 (n=89) | 0.0 | 2.7% | 2.2% | 12.9 | 73 | 64 | 0.8 | 64/64 (mm=0) |
| `one_active` | `tmux-attach` | 1.4 / 3.2 / 14.0 (n=87) | 21.0 | 22.6% | 8.1% | 107.3 | 198 | 128 | 37.4 | 64/64 (mm=0) |
| `one_active` | `stream-mux` | 0.9 / 1.9 / 6.7 (n=88) | 19.0 | 13.8% | 4.0% | 13.3 | 73 | 64 | 18.3 | 64/64 (mm=0) |
| `all_logs` | `tmux-attach` | 2.1 / 8.5 / 26.0 (n=87) | 90.3 | 19.6% | 13.8% | 109.1 | 198 | 128 | 88.0 | 64/64 (mm=0) |
| `all_logs` | `stream-mux` | 1.4 / 5.4 / 17.0 (n=88) | 67.3 | 11.3% | 7.2% | 15.1 | 73 | 64 | 80.4 | 64/64 (mm=0) |
| `all_tui` | `tmux-attach` | 1.8 / 55.0 / 68.1 (n=85) | 303.0 | 18.2% | 21.4% | 106.7 | 198 | 128 | 563.8 | 64/64 (mm=0) |
| `all_tui` | `stream-mux` | 2.3 / 54.0 / 73.4 (n=87) | 285.0 | 14.8% | 19.8% | 13.3 | 73 | 64 | 540.3 | 64/64 (mm=0) |
| `focused_flood` | `tmux-attach` | 1.7 / 6.4 / 11.9 (n=116) | 60.0 | 24.0% | 15.4% | 113.6 | 198 | 128 | 189.8 | 64/64 (mm=0) |
| `focused_flood` | `stream-mux` | 1.3 / 9.5 / 13.1 (n=116) | 54.0 | 19.0% | 10.5% | 19.8 | 73 | 64 | 193.2 | 64/64 (mm=0) |
| `churn` | `tmux-attach` | 1.8 / 35.0 / 78.3 (n=79) | 581.0 | 21.8% | 16.6% | 106.8 | 198 | 128 | 308.5 | 64/64 (mm=0) |
| `churn` | `stream-mux` | 1.3 / 14.9 / 51.8 (n=79) | 566.0 | 15.8% | 11.8% | 13.1 | 73 | 64 | 275.1 | 64/64 (mm=0) |
| `resize` | `tmux-attach` | 1.7 / 2.7 / 6.1 (n=73) | 0.0 | 8.4% | 12.0% | 110.3 | 198 | 128 | 129.7 | 64/64 (mm=0) |
| `resize` | `stream-mux` | 1.2 / 2.2 / 2.8 (n=75) | 0.0 | 5.1% | 8.6% | 16.2 | 73 | 64 | 118.5 | 64/64 (mm=0) |
| `slow_reader` | `tmux-attach` | 1.7 / 4.8 / 18.2 (n=88) | 58.0 | 20.4% | 12.1% | 110.1 | 198 | 128 | 97.1 | 64/64 (mm=0) |
| `slow_reader` | `stream-mux` | 1.2 / 4.0 / 7.3 (n=88) | 32.0 | 14.0% | 7.3% | 16.3 | 74 | 64 | 108.9 | 64/64 (mm=0) |

## Scale N = 100

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `idle` | `tmux-attach` | 2.6 / 4.6 / 5.9 (n=87) | 0.0 | 9.4% | 7.3% | 165.5 | 306 | 200 | 35.0 | 100/100 (mm=0) |
| `idle` | `stream-mux` | 2.0 / 5.5 / 9.7 (n=88) | 0.0 | 5.0% | 3.2% | 15.2 | 109 | 100 | 0.7 | 100/100 (mm=0) |
| `one_active` | `tmux-attach` | 2.1 / 4.4 / 21.3 (n=86) | 26.0 | 31.9% | 9.1% | 166.1 | 306 | 200 | 49.7 | 100/100 (mm=0) |
| `one_active` | `stream-mux` | 1.5 / 2.9 / 6.8 (n=88) | 21.0 | 23.6% | 4.2% | 15.7 | 109 | 100 | 18.3 | 100/100 (mm=0) |
| `all_logs` | `tmux-attach` | 2.6 / 8.9 / 30.9 (n=87) | 98.3 | 26.3% | 15.7% | 169.3 | 306 | 200 | 137.4 | 100/100 (mm=0) |
| `all_logs` | `stream-mux` | 2.4 / 11.0 / 23.5 (n=88) | 75.3 | 22.6% | 12.2% | 18.9 | 110 | 100 | 126.6 | 100/100 (mm=0) |
| `all_tui` | `tmux-attach` | 2.8 / 58.4 / 98.9 (n=82) | 323.0 | 26.6% | 31.4% | 166.0 | 306 | 200 | 884.9 | 100/100 (mm=0) |
| `all_tui` | `stream-mux` | 2.9 / 95.1 / 125.1 (n=82) | 297.0 | 22.6% | 28.1% | 15.8 | 109 | 100 | 843.7 | 100/100 (mm=0) |
| `focused_flood` | `tmux-attach` | 3.1 / 26.2 / 38.1 (n=115) | 80.0 | 40.5% | 23.6% | 176.2 | 307 | 200 | 297.0 | 100/100 (mm=0) |
| `focused_flood` | `stream-mux` | 12.9 / 54.7 / 108.0 (n=109) | 82.0 | 32.3% | 17.0% | 26.2 | 109 | 100 | 301.9 | 100/100 (mm=0) |
| `churn` | `tmux-attach` | 11.9 / 237.4 / 375.1 (n=37) | 741.0 | 37.2% | 26.0% | 166.1 | 306 | 200 | 459.6 | 100/100 (mm=0) |
| `churn` | `stream-mux` | 3.7 / 56.9 / 144.1 (n=65) | 649.0 | 30.9% | 18.3% | 15.9 | 109 | 100 | 425.9 | 100/100 (mm=0) |
| `resize` | `tmux-attach` | 3.8 / 6.7 / 10.1 (n=65) | 0.0 | 19.5% | 21.2% | 171.0 | 306 | 200 | 198.5 | 100/100 (mm=0) |
| `resize` | `stream-mux` | 2.6 / 5.7 / 7.0 (n=64) | 0.0 | 11.5% | 15.6% | 20.3 | 109 | 100 | 181.1 | 100/100 (mm=0) |
| `slow_reader` | `tmux-attach` | 3.2 / 10.6 / 15.4 (n=86) | 80.0 | 34.4% | 18.2% | 170.9 | 306 | 200 | 152.9 | 100/100 (mm=0) |
| `slow_reader` | `stream-mux` | 2.3 / 9.3 / 28.5 (n=87) | 30.0 | 26.3% | 12.5% | 20.6 | 109 | 100 | 171.0 | 100/100 (mm=0) |

## Scale N = 256

| Workload | Backend | Echo p50 / p95 / p99 ms | Worst Freshness ms | Srv CPU% | Rcv CPU% | Mux RSS MiB | Srv FDs | PTYs | RX KiB/s | Screen OK |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `idle` | `tmux-attach` | 14.6 / 27.8 / 140.9 (n=76) | 0.0 | 45.1% | 18.7% | 420.1 | 774 | 512 | 87.9 | 256/256 (mm=0) |
| `idle` | `stream-mux` | 5.3 / 6.5 / 7.0 (n=89) | 0.0 | 13.2% | 2.3% | 25.7 | 265 | 256 | 0.5 | 256/256 (mm=0) |
| `one_active` | `tmux-attach` | 8.7 / 11.7 / 23.2 (n=85) | 73.0 | 90.4% | 18.3% | 420.9 | 774 | 512 | 100.8 | 256/256 (mm=0) |
| `one_active` | `stream-mux` | 6.5 / 9.3 / 17.5 (n=88) | 27.0 | 65.8% | 4.5% | 26.1 | 265 | 256 | 18.3 | 256/256 (mm=0) |
| `all_logs` | `tmux-attach` | 36.4 / 128.3 / 263.5 (n=77) | 278.7 | 80.9% | 40.8% | 429.6 | 774 | 512 | 334.1 | 256/256 (mm=0) |
| `all_logs` | `stream-mux` | 12.6 / 43.9 / 52.8 (n=87) | 102.7 | 58.6% | 18.1% | 35.1 | 266 | 256 | 323.4 | 256/256 (mm=0) |
| `all_tui` | `tmux-attach` | 192.8 / 351.1 / 351.2 (n=30) | 446.0 | 79.8% | 84.9% | 421.8 | 774 | 512 | 2219.2 | 256/256 (mm=0) |
| `all_tui` | `stream-mux` | 498.5 / 537.4 / 537.4 (n=13) | 804.0 | 77.1% | 61.8% | 27.9 | 265 | 256 | 2028.6 | 256/256 (mm=0) |
| `focused_flood` | `tmux-attach` | 49.8 / 289.0 / 308.5 (n=67) | 307.0 | 89.3% | 57.7% | 447.9 | 774 | 512 | 743.3 | 256/256 (mm=0) |
| `focused_flood` | `stream-mux` | 24.8 / 123.3 / 276.8 (n=96) | 87.0 | 87.8% | 35.1% | 54.2 | 265 | 256 | 771.1 | 256/256 (mm=0) |
| `churn` | `tmux-attach` | 16.3 / 348.1 / 433.7 (n=21) | 709.0 | 81.4% | 47.5% | 421.1 | 774 | 512 | 1167.9 | 256/256 (mm=0) |
| `churn` | `stream-mux` | 8.7 / 306.4 / 374.6 (n=23) | 611.0 | 72.5% | 38.8% | 27.0 | 265 | 256 | 1078.4 | 256/256 (mm=0) |
| `resize` | `tmux-attach` | 7.8 / 14.7 / 14.7 (n=19) | 0.0 | 72.9% | 25.7% | 434.1 | 774 | 512 | 376.5 | 256/256 (mm=0) |
| `resize` | `stream-mux` | 5.7 / 7.2 / 8.2 (n=27) | 0.0 | 54.2% | 25.8% | 38.6 | 265 | 256 | 454.4 | 256/256 (mm=0) |
| `slow_reader` | `tmux-attach` | 24.8 / 104.6 / 172.5 (n=82) | 161.0 | 85.9% | 42.1% | 433.9 | 775 | 512 | 365.8 | 256/256 (mm=0) |
| `slow_reader` | `stream-mux` | 15.8 / 36.6 / 45.6 (n=87) | 78.0 | 70.1% | 23.3% | 39.5 | 265 | 256 | 438.2 | 256/256 (mm=0) |

## Shard Timings & Replay Commands

| Raw JSON | Backend | Scale | Shard | Wall (s) | Timeout (s) | Passed |
| --- | --- | ---: | --- | ---: | ---: | --- |
| `raw/stream-mux-n1-all.json` | `stream-mux` | 1 | `all` | 56.113 | 360 | PASS |
| `raw/stream-mux-n100-steady.json` | `stream-mux` | 100 | `steady` | 36.607 | 360 | PASS |
| `raw/stream-mux-n100-stress.json` | `stream-mux` | 100 | `stress` | 37.718 | 360 | PASS |
| `raw/stream-mux-n16-all.json` | `stream-mux` | 16 | `all` | 58.523 | 360 | PASS |
| `raw/stream-mux-n256-steady.json` | `stream-mux` | 256 | `steady` | 51.539 | 360 | PASS |
| `raw/stream-mux-n256-stress.json` | `stream-mux` | 256 | `stress` | 53.198 | 360 | PASS |
| `raw/stream-mux-n64-steady.json` | `stream-mux` | 64 | `steady` | 33.197 | 360 | PASS |
| `raw/stream-mux-n64-stress.json` | `stream-mux` | 64 | `stress` | 33.373 | 360 | PASS |
| `raw/tmux-attach-n1-all.json` | `tmux-attach` | 1 | `all` | 56.817 | 360 | PASS |
| `raw/tmux-attach-n100-steady.json` | `tmux-attach` | 100 | `steady` | 37.485 | 360 | PASS |
| `raw/tmux-attach-n100-stress.json` | `tmux-attach` | 100 | `stress` | 39.727 | 360 | PASS |
| `raw/tmux-attach-n16-all.json` | `tmux-attach` | 16 | `all` | 59.396 | 360 | PASS |
| `raw/tmux-attach-n256-steady.json` | `tmux-attach` | 256 | `steady` | 60.792 | 360 | PASS |
| `raw/tmux-attach-n256-stress.json` | `tmux-attach` | 256 | `stress` | 62.436 | 360 | PASS |
| `raw/tmux-attach-n64-steady.json` | `tmux-attach` | 64 | `steady` | 34.032 | 360 | PASS |
| `raw/tmux-attach-n64-stress.json` | `tmux-attach` | 64 | `stress` | 34.151 | 360 | PASS |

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

### Baseline A & B vs Frozen HM4 Budgets

- **`tmux-attach`:** 0/24 budget cells pass (`overall=FAIL`)
  - N=64 `idle`: server_cpu=4.97% > 3.0%; mux_rss=106.69MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `one_active`: echo p99=14.015ms > 8.0ms; server_cpu=22.55% > 12.0%; mux_rss=107.35MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `all_logs`: echo p99=25.976ms > 16.0ms; mux_rss=109.07MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `all_tui`: echo p99=68.093ms > 16.0ms; mux_rss=106.74MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `focused_flood`: mux_rss=113.6MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `churn`: echo p99=78.346ms > 25.0ms; mux_rss=106.82MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `resize`: mux_rss=110.33MiB > 64.0MiB; total_ptys=128 > 64
  - N=64 `slow_reader`: echo p99=18.18ms > 16.0ms; mux_rss=110.09MiB > 64.0MiB; total_ptys=128 > 64
  - N=100 `idle`: server_cpu=9.43% > 5.0%; mux_rss=165.48MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `one_active`: echo p99=21.269ms > 10.0ms; server_cpu=31.93% > 15.0%; mux_rss=166.11MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `all_logs`: echo p99=30.901ms > 20.0ms; mux_rss=169.27MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `all_tui`: echo p99=98.92ms > 20.0ms; mux_rss=166.0MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `focused_flood`: echo p99=38.145ms > 20.0ms; mux_rss=176.25MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `churn`: echo p50=11.909ms > 8.0ms; echo p99=375.13ms > 30.0ms; mux_rss=166.07MiB > 96.0MiB; total_ptys=200 > 100; worst_freshness=741.0ms > 650.0ms
  - N=100 `resize`: echo p50=3.817ms > 3.0ms; echo p99=10.082ms > 10.0ms; mux_rss=170.99MiB > 96.0MiB; total_ptys=200 > 100
  - N=100 `slow_reader`: mux_rss=170.9MiB > 96.0MiB; total_ptys=200 > 100
  - N=256 `idle`: echo p50=14.624ms > 4.0ms; echo p99=140.851ms > 12.0ms; server_cpu=45.11% > 10.0%; mux_rss=420.15MiB > 192.0MiB; total_ptys=512 > 256
  - N=256 `one_active`: echo p50=8.672ms > 5.0ms; echo p99=23.2ms > 15.0ms; server_cpu=90.41% > 25.0%; mux_rss=420.86MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=73.0ms > 40.0ms
  - N=256 `all_logs`: echo p50=36.384ms > 8.0ms; echo p99=263.544ms > 25.0ms; mux_rss=429.63MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=278.667ms > 150.0ms
  - N=256 `all_tui`: echo p50=192.818ms > 10.0ms; echo p99=351.239ms > 35.0ms; mux_rss=421.81MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=446.0ms > 400.0ms
  - N=256 `focused_flood`: echo p50=49.825ms > 8.0ms; echo p99=308.497ms > 25.0ms; mux_rss=447.87MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=307.0ms > 150.0ms
  - N=256 `churn`: echo p50=16.287ms > 10.0ms; echo p99=433.66ms > 40.0ms; mux_rss=421.15MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=709.0ms > 700.0ms
  - N=256 `resize`: echo p50=7.81ms > 5.0ms; server_cpu=72.91% > 35.0%; mux_rss=434.1MiB > 192.0MiB; total_ptys=512 > 256
  - N=256 `slow_reader`: echo p50=24.788ms > 8.0ms; echo p99=172.465ms > 25.0ms; mux_rss=433.85MiB > 192.0MiB; total_ptys=512 > 256; worst_freshness=161.0ms > 150.0ms
- **`stream-mux`:** 6/24 budget cells pass (`overall=FAIL`)
  - N=64 `one_active`: server_cpu=13.82% > 12.0%
  - N=64 `all_logs`: echo p99=17.045ms > 16.0ms
  - N=64 `all_tui`: echo p99=73.419ms > 16.0ms
  - N=64 `churn`: echo p99=51.773ms > 25.0ms
  - N=100 `one_active`: server_cpu=23.64% > 15.0%
  - N=100 `all_logs`: echo p99=23.46ms > 20.0ms
  - N=100 `all_tui`: echo p99=125.122ms > 20.0ms
  - N=100 `focused_flood`: echo p50=12.92ms > 6.0ms; echo p99=107.97ms > 20.0ms
  - N=100 `churn`: echo p99=144.126ms > 30.0ms
  - N=100 `slow_reader`: echo p99=28.513ms > 20.0ms
  - N=256 `idle`: echo p50=5.335ms > 4.0ms; server_cpu=13.15% > 10.0%
  - N=256 `one_active`: echo p50=6.495ms > 5.0ms; echo p99=17.491ms > 15.0ms; server_cpu=65.76% > 25.0%
  - N=256 `all_logs`: echo p50=12.561ms > 8.0ms; echo p99=52.787ms > 25.0ms
  - N=256 `all_tui`: echo p50=498.466ms > 10.0ms; echo p99=537.366ms > 35.0ms; worst_freshness=804.0ms > 400.0ms
  - N=256 `focused_flood`: echo p50=24.837ms > 8.0ms; echo p99=276.767ms > 25.0ms
  - N=256 `churn`: echo p99=374.579ms > 40.0ms
  - N=256 `resize`: echo p50=5.701ms > 5.0ms; server_cpu=54.22% > 35.0%
  - N=256 `slow_reader`: echo p50=15.775ms > 8.0ms; echo p99=45.634ms > 25.0ms

