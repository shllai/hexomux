#!/usr/bin/env python3
"""CLI entrypoint for the isolated HexoMux before/after benchmark harness."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
import time
from pathlib import Path

# Allow running directly as `python3 bench/run_bench.py` from repo root.
_BENCH_DIR = Path(__file__).resolve().parent
if str(_BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(_BENCH_DIR))

from harness.metrics import collect_hardware_metadata  # noqa: E402
from harness.runner import RunConfig, run_cell  # noqa: E402
from harness.workloads import (  # noqa: E402
    ALL_WORKLOADS,
    DEFAULT_DURATION_SECS,
    DEFAULT_WALL_TIMEOUT_SECS,
    SHARDS,
)


def _discover_workload_bin(repo_root: Path) -> str:
    candidates = [
        repo_root / "target" / "release" / "hexomux-bench-workload",
        repo_root / "target" / "debug" / "hexomux-bench-workload",
    ]
    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return str(c)
    raise FileNotFoundError(
        "hexomux-bench-workload binary not found; build it with "
        "`cargo build --release -p hexomux-bench-workload`"
    )


def _discover_hexomuxd_bin(repo_root: Path) -> str:
    candidates = [
        repo_root / "target" / "release" / "hexomuxd",
        repo_root / "target" / "debug" / "hexomuxd",
    ]
    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return str(c)
    raise FileNotFoundError(
        "hexomuxd binary not found; build it with "
        "`cargo build --release -p hexomux-daemon --bin hexomuxd`"
    )


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Run isolated HexoMux before/after benchmark shards."
    )
    p.add_argument(
        "--backend",
        required=True,
        choices=["tmux-attach", "stream-mux", "hexomux"],
        help="Multiplexer backend under test.",
    )
    p.add_argument(
        "--tmux-bin",
        default=None,
        help="Path to tmux binary (defaults to `tmux` on PATH).",
    )
    p.add_argument(
        "--hexomuxd-bin",
        default=None,
        help="Path to compiled `hexomuxd` binary (defaults to target/release/hexomuxd).",
    )
    p.add_argument(
        "--commit-sha",
        default=None,
        help="Optional git commit SHA label of the binary under test (e.g. 798e2488, 8f08bb29).",
    )
    p.add_argument(
        "--workload-bin",
        default=None,
        help="Path to compiled `hexomux-bench-workload` binary.",
    )
    p.add_argument(
        "--scale",
        type=int,
        required=True,
        help="Number of simultaneous live terminals (e.g. 1, 16, 64, 100, 256).",
    )
    p.add_argument(
        "--shard",
        default="all",
        choices=list(SHARDS.keys()),
        help="Named workload shard to run (ignored if --workloads is provided).",
    )
    p.add_argument(
        "--workloads",
        default=None,
        help=f"Comma-separated subset of workloads from {','.join(ALL_WORKLOADS)}.",
    )
    p.add_argument(
        "--duration-secs",
        type=float,
        default=DEFAULT_DURATION_SECS,
        help=f"Steady-state measurement duration per workload in seconds (default: {DEFAULT_DURATION_SECS}).",
    )
    p.add_argument(
        "--wall-timeout-secs",
        type=int,
        default=DEFAULT_WALL_TIMEOUT_SECS,
        help=f"Hard wall-clock timeout for the entire shard including teardown (default: {DEFAULT_WALL_TIMEOUT_SECS}s).",
    )
    p.add_argument(
        "--fault-inject",
        default=None,
        choices=["corrupt-screen", "hang"],
        help="Deliberate fault injection for oracle & timeout-cleanup verification.",
    )
    p.add_argument(
        "--output",
        default=None,
        help="Optional output path to write JSON report.",
    )
    p.add_argument(
        "--quiet",
        action="store_true",
        help="Suppress per-cell progress output to stderr.",
    )
    return p.parse_args(argv)


def _format_cell_summary(res: dict[str, object]) -> str:
    if res.get("timed_out"):
        return (
            f"  [TIMEOUT] {res['backend']} N={res['scale']} {res['workload']} "
            f"wall={res['total_wall_secs']}s cleanup_ok={res.get('cleanup', {}).get('cleanup_ok')}"
        )
    echo = res["focused_input_to_echo"]  # type: ignore[index]
    rsrc = res["resources"]  # type: ignore[index]
    thr = res["throughput"]  # type: ignore[index]
    fr = res["neighbor_freshness"]  # type: ignore[index]
    sc = res["screen_correctness"]  # type: ignore[index]
    status = "PASS" if res["passed"] else "FAIL"
    qp = res.get("queue_peaks")
    qp_str = ""
    if isinstance(qp, dict):
        qp_str = (
            f" | qpeak dirty={qp.get('peak_dirty_queue_len', 0)} "
            f"ctrl={qp.get('peak_ctrl_queue_len', 0)} "
            f"stg={qp.get('peak_total_staging_bytes', 0)/1024:.1f}KiB "
            f"coal={qp.get('coalesced_frames', 0)} "
            f"resync={qp.get('laggard_resyncs', 0)}"
        )
    return (
        f"  [{status}] {res['backend']} N={res['scale']} {res['workload']:13s} | "
        f"echo p50/p95/p99={echo['p50_ms']}/{echo['p95_ms']}/{echo['p99_ms']}ms (n={echo['sample_count']}) | "
        f"fresh_max={fr['worst_ms']}ms | "
        f"cpu srv/hlp/rcv={rsrc['server_cpu_pct_avg']}/{rsrc['helper_cpu_pct_avg']}/{rsrc['receiver_cpu_pct_avg']}% | "
        f"rss srv+hlp={rsrc['mux_total_rss_mib_peak']}MiB | "
        f"ptys={rsrc['total_ptys_peak']} | "
        f"rx={thr['rx_bytes_per_sec']/1024:.1f}KiB/s | "
        f"ok={sc['terminals_passed']}/{sc['terminals_checked']} mm={sc['mismatch_count']}"
        f"{qp_str} | wall={res['total_wall_secs']}s"
    )


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    repo_root = _BENCH_DIR.parent

    if args.backend == "hexomux":
        backend_bin = args.hexomuxd_bin or _discover_hexomuxd_bin(repo_root)
    else:
        backend_bin = args.tmux_bin or shutil.which("tmux")
        if not backend_bin:
            print("error: tmux binary not found (pass --tmux-bin)", file=sys.stderr)
            return 2

    workload_bin = args.workload_bin or _discover_workload_bin(repo_root)

    if args.workloads:
        workloads = [w.strip() for w in args.workloads.split(",") if w.strip()]
        for w in workloads:
            if w not in ALL_WORKLOADS:
                print(f"error: unknown workload {w!r}", file=sys.stderr)
                return 2
        shard_label = "custom"
    else:
        workloads = list(SHARDS[args.shard])
        shard_label = args.shard

    t_shard_start = time.monotonic()
    shard_deadline = t_shard_start + args.wall_timeout_secs
    results: list[dict[str, object]] = []
    any_timeout = False
    all_passed = True

    if not args.quiet:
        print(
            f"==> Running shard={shard_label} backend={args.backend} scale={args.scale} "
            f"workloads={workloads} timeout={args.wall_timeout_secs}s",
            file=sys.stderr,
            flush=True,
        )

    for wname in workloads:
        rem = int(shard_deadline - time.monotonic())
        if rem <= 1:
            any_timeout = True
            all_passed = False
            results.append(
                {
                    "backend": args.backend,
                    "scale": args.scale,
                    "workload": wname,
                    "timed_out": True,
                    "passed": False,
                    "error": f"shard wall timeout ({args.wall_timeout_secs}s) exhausted before starting {wname}",
                    "total_wall_secs": 0.0,
                    "cleanup": {"cleanup_ok": True},
                }
            )
            break

        cfg = RunConfig(
            backend_name=args.backend,
            binary_path=backend_bin,
            workload_bin=workload_bin,
            scale=args.scale,
            workload_name=wname,
            duration_secs=args.duration_secs,
            wall_timeout_secs=rem,
            fault_inject=args.fault_inject,
        )
        res = run_cell(cfg)
        results.append(res)
        if not args.quiet:
            print(_format_cell_summary(res), file=sys.stderr, flush=True)
        if res.get("timed_out"):
            any_timeout = True
            all_passed = False
            break
        if not res.get("passed"):
            all_passed = False

    shard_wall = round(time.monotonic() - t_shard_start, 3)

    bin_flag = "--hexomuxd-bin" if args.backend == "hexomux" else "--tmux-bin"
    replay_cmd = (
        f"python3 bench/run_bench.py --backend {args.backend} {bin_flag} {backend_bin} "
        f"--scale {args.scale} --shard {shard_label} --duration-secs {args.duration_secs} "
        f"--wall-timeout-secs {args.wall_timeout_secs}"
    )
    if args.workloads:
        replay_cmd += f" --workloads {args.workloads}"
    if args.commit_sha:
        replay_cmd += f" --commit-sha {args.commit_sha}"

    report: dict[str, object] = {
        "schema_version": 1,
        "backend": args.backend,
        "commit_sha": args.commit_sha,
        "scale": args.scale,
        "shard": shard_label,
        "workloads": workloads,
        "wall_timeout_secs": args.wall_timeout_secs,
        "shard_wall_secs": shard_wall,
        "timed_out": any_timeout,
        "passed": all_passed and not any_timeout,
        "replay_command": replay_cmd,
        "hardware": collect_hardware_metadata(
            tmux_a_bin=backend_bin if args.backend == "tmux-attach" else None,
            tmux_b_bin=backend_bin if args.backend == "stream-mux" else None,
        ),
        "cells": results,
    }

    encoded = json.dumps(report, indent=2)
    if args.output:
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(encoded + "\n", encoding="utf-8")
    else:
        print(encoded)

    if any_timeout:
        return 124
    return 0 if all_passed else 1


if __name__ == "__main__":
    sys.exit(main())
