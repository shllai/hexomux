#!/usr/bin/env python3
"""Unit, oracle cross-language, and deliberate fault-injection tests for `bench/`."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

_BENCH_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _BENCH_DIR.parent
if str(_BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(_BENCH_DIR))

from harness.oracle import (  # noqa: E402
    expected_idle_rows,
    expected_log_done,
    expected_log_line,
    expected_resize_rows,
    expected_tui_rows,
    verify_idle_screen,
)
from harness.vt100 import VT100Screen  # noqa: E402


def _find_workload_bin() -> str:
    for p in (
        _REPO_ROOT / "target" / "release" / "hexomux-bench-workload",
        _REPO_ROOT / "target" / "debug" / "hexomux-bench-workload",
    ):
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)
    raise FileNotFoundError("build hexomux-bench-workload first with cargo build")


def _find_hexomuxd_bin() -> str | None:
    for p in (
        _REPO_ROOT / "target" / "release" / "hexomuxd",
        _REPO_ROOT / "target" / "debug" / "hexomuxd",
    ):
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)
    return None


def test_vt100_decoder() -> None:
    # 1. CUP, EL, REP, pending-wrap, alt screen, and 1-byte chunked CSI splitting
    scr = VT100Screen(cols=10, rows=4)
    stream = (
        b"\x1b[?1049h"
        b"\x1b[1;1H0123456789"  # exact full width -> pending wrap, must NOT scroll
        b"\x1b[2;1H+-\x1b[6b+"  # REP repeats '-' 6 times -> +-------+ (9 chars)
        b"\x1b[3;1HABCDEFGHIJ\x1b[3;4H\x1b[2P"  # DCH deletes 2 chars at col 3
        b"\x1b[4;1HBOTTOM\x1b[K"
    )
    # Feed 1 byte at a time to verify incremental escape sequence buffering
    for i in range(len(stream)):
        scr.feed(stream[i : i + 1])

    assert scr.row_exact(0) == "0123456789", repr(scr.row_exact(0))
    assert scr.row_text(1) == "+-------+", repr(scr.row_text(1))
    assert scr.row_text(2) == "ABCFGHIJ", repr(scr.row_text(2))
    assert scr.row_text(3) == "BOTTOM", repr(scr.row_text(3))

    # 2. DECSTBM scroll region + IL/DL/SU/SD
    scr2 = VT100Screen(cols=10, rows=5)
    scr2.feed(
        b"\x1b[1;1HHDR"
        b"\x1b[2;1HL1\x1b[3;1HL2\x1b[4;1HL3"
        b"\x1b[5;1HFTR"
        b"\x1b[2;4r"  # scroll region rows 2..4 (1-indexed)
        b"\x1b[4;1H\nL4"
    )
    assert scr2.row_text(0) == "HDR"
    assert scr2.row_text(1) == "L2"
    assert scr2.row_text(2) == "L3"
    assert scr2.row_text(3) == "L4"
    assert scr2.row_text(4) == "FTR"

    # 3. Resize preserves dims cleanly
    scr2.resize(12, 6)
    assert scr2.cols == 12 and scr2.rows == 6
    print("PASS: test_vt100_decoder")


def test_rust_python_oracle_parity(workload_bin: str) -> None:
    def dump(mode: str, seq: int = 17, cols: int = 80, rows: int = 24, corrupt_row: int = -1) -> list[str]:
        cmd = [
            workload_bin,
            "--mode", mode,
            "--seed", "20260401",
            "--term-id", "7",
            "--incarnation", "2",
            "--cols", str(cols),
            "--rows", str(rows),
            "--dump-sample", str(seq),
        ]
        if corrupt_row >= 0:
            cmd.extend(["--fault-corrupt-row", str(corrupt_row)])
        return subprocess.check_output(cmd, text=True).splitlines()

    # idle
    assert dump("idle") == expected_idle_rows(20260401, 7, 2, 80, 24, is_echo=False)
    # echo
    assert dump("echo") == expected_idle_rows(20260401, 7, 2, 80, 24, is_echo=True)
    # log
    log_out = dump("log", seq=123)
    assert log_out[0] == expected_log_line(20260401, 7, 2, 123)
    assert log_out[1] == expected_log_done(7, 2, 123)
    # tui & echo-tui
    tui_exp = [f"{r}:{l}" for r, l in expected_tui_rows(20260401, 7, 2, 42, 80, 24, True, False)]
    assert dump("tui", seq=42) == tui_exp
    etui_exp = [f"{r}:{l}" for r, l in expected_tui_rows(20260401, 7, 2, 42, 80, 24, True, True)]
    assert dump("echo-tui", seq=42) == etui_exp
    # resize across geometries
    for c, r in ((80, 24), (100, 30), (64, 18)):
        assert dump("resize", seq=3, cols=c, rows=r) == expected_resize_rows(20260401, 7, 2, 3, c, r)

    # Deliberate corruption detection via oracle
    corrupt_rows = dump("idle", corrupt_row=5)
    scr = VT100Screen(cols=80, rows=24)
    for idx, line in enumerate(corrupt_rows):
        scr.feed(f"\x1b[{idx + 1};1H{line}\x1b[K".encode("ascii"))
    mm = verify_idle_screen(scr, 20260401, 7, 2, is_echo=False)
    assert len(mm) >= 1 and mm[0].row == 5, f"expected row 5 mismatch, got {mm}"
    print("PASS: test_rust_python_oracle_parity")


def test_live_tmux_and_fault_injection(workload_bin: str) -> None:
    tmux_bin = shutil.which("tmux")
    if not tmux_bin:
        print("SKIP: test_live_tmux_and_fault_injection (tmux not installed on PATH)")
        return

    with tempfile.TemporaryDirectory(prefix="hm-test-") as td:
        # 1. Clean smoke cell (N=2: idle, focused_flood, resize) -> MUST PASS
        ok_json = Path(td) / "ok.json"
        res = subprocess.run(
            [
                sys.executable,
                str(_BENCH_DIR / "run_bench.py"),
                "--backend", "tmux-attach",
                "--tmux-bin", tmux_bin,
                "--workload-bin", workload_bin,
                "--scale", "2",
                "--workloads", "idle,focused_flood,resize",
                "--duration-secs", "1.5",
                "--wall-timeout-secs", "60",
                "--output", str(ok_json),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=90,
        )
        assert res.returncode == 0, f"expected smoke pass rc=0, got {res.returncode}\nstderr={res.stderr}"
        data = json.loads(ok_json.read_text(encoding="utf-8"))
        assert data["passed"] is True
        assert len(data["cells"]) == 3
        for cell in data["cells"]:
            assert cell["passed"] is True, f"cell failed: {cell}"
            assert cell["screen_correctness"]["mismatch_count"] == 0
            assert cell["cleanup"]["cleanup_ok"] is True
            assert cell["focused_input_to_echo"]["sample_count"] > 0
        print("PASS: test_live_tmux_smoke (N=2 idle,focused_flood,resize)")

        # 2. Deliberate fault test #1: broken-screen detection -> MUST FAIL with mismatch diff
        bad_json = Path(td) / "bad_screen.json"
        res_bad = subprocess.run(
            [
                sys.executable,
                str(_BENCH_DIR / "run_bench.py"),
                "--backend", "tmux-attach",
                "--tmux-bin", tmux_bin,
                "--workload-bin", workload_bin,
                "--scale", "2",
                "--workloads", "idle",
                "--duration-secs", "1.0",
                "--wall-timeout-secs", "30",
                "--fault-inject", "corrupt-screen",
                "--output", str(bad_json),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=45,
        )
        assert res_bad.returncode == 1, f"expected broken-screen rc=1, got {res_bad.returncode}"
        bad_data = json.loads(bad_json.read_text(encoding="utf-8"))
        assert bad_data["passed"] is False
        cell0 = bad_data["cells"][0]
        assert cell0["screen_correctness"]["passed"] is False
        assert cell0["screen_correctness"]["mismatch_count"] >= 1
        assert cell0["screen_correctness"]["mismatches_sample"][0]["row"] == 5
        assert cell0["cleanup"]["cleanup_ok"] is True
        print("PASS: test_fault_broken_screen_detection")

        # 3. Deliberate fault test #2: hard wall-clock timeout cleanup -> MUST exit 124 with 0 leaks
        to_json = Path(td) / "timeout.json"
        t0 = time.monotonic()
        res_to = subprocess.run(
            [
                sys.executable,
                str(_BENCH_DIR / "run_bench.py"),
                "--backend", "tmux-attach",
                "--tmux-bin", tmux_bin,
                "--workload-bin", workload_bin,
                "--scale", "2",
                "--workloads", "idle",
                "--duration-secs", "30.0",
                "--wall-timeout-secs", "3",
                "--fault-inject", "hang",
                "--output", str(to_json),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=20,
        )
        elapsed = time.monotonic() - t0
        assert res_to.returncode == 124, f"expected timeout rc=124, got {res_to.returncode}\nstderr={res_to.stderr}"
        assert elapsed < 10.0, f"timeout cleanup took too long: {elapsed:.2f}s"
        to_data = json.loads(to_json.read_text(encoding="utf-8"))
        assert to_data["timed_out"] is True
        assert to_data["passed"] is False
        cell_to = to_data["cells"][0]
        assert cell_to["timed_out"] is True
        cl = cell_to["cleanup"]
        assert cl["cleanup_ok"] is True, f"cleanup leaked: {cl}"
        assert cl["server_alive_after_cleanup"] is False
        assert cl["helpers_alive_after_cleanup"] == 0
        assert cl["socket_dir_exists_after_cleanup"] is False
        # Double-check server PID is truly gone from OS
        spid = cl.get("server_pid", 0)
        if spid > 0:
            try:
                os.kill(spid, 0)
                raise AssertionError(f"server pid {spid} still alive!")
            except ProcessLookupError:
                pass
        print(f"PASS: test_fault_timeout_cleanup (exited rc=124 in {elapsed:.2f}s, 0 leaks)")


def test_committed_baselines_and_budgets() -> None:
    raw_dir = _BENCH_DIR / "baselines" / "raw"
    raw_files = sorted(raw_dir.glob("*.json"))
    assert len(raw_files) == 16, f"expected 16 raw baseline shards, found {len(raw_files)}"

    seen: set[tuple[str, int, str]] = set()
    for rf in raw_files:
        data = json.loads(rf.read_text(encoding="utf-8"))
        assert data["passed"] is True, f"baseline shard failed: {rf.name}"
        assert data["timed_out"] is False, f"baseline shard timed out: {rf.name}"
        assert data["shard_wall_secs"] <= 300.0, f"shard exceeded 5 min target: {rf.name}"
        for cell in data["cells"]:
            assert cell["passed"] is True, f"cell failed in {rf.name}: {cell['workload']}"
            assert cell["screen_correctness"]["mismatch_count"] == 0
            assert cell["cleanup"]["cleanup_ok"] is True
            seen.add((cell["backend"], int(cell["scale"]), cell["workload"]))

    # Verify full 2 backends x 5 scales x 8 workloads = 80 cells
    assert len(seen) == 80, f"expected 80 unique baseline cells, found {len(seen)}"

    hw = json.loads((_BENCH_DIR / "baselines" / "hardware.json").read_text(encoding="utf-8"))
    assert hw["baseline_a_tmux_attach"]["commit_short"] == "798e2488"
    assert hw["baseline_b_stream_mux"]["commit_short"] == "8f08bb29"

    budgets = json.loads((_BENCH_DIR / "baselines" / "budgets.json").read_text(encoding="utf-8"))
    assert budgets["status"] == "frozen_for_hm4"
    assert set(budgets["scale_budgets"].keys()) == {"64", "100", "256"}

    # Verify summarize.py executes cleanly against committed baselines
    res = subprocess.run(
        [sys.executable, str(_BENCH_DIR / "summarize.py")],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=30,
    )
    assert res.returncode == 0, f"summarize.py failed: {res.stderr}"
    print("PASS: test_committed_baselines_and_budgets (80 cells verified)")


def test_live_hexomux_and_fault_injection(workload_bin: str) -> None:
    hexomuxd_bin = _find_hexomuxd_bin()
    if not hexomuxd_bin:
        print("SKIP: test_live_hexomux_and_fault_injection (hexomuxd binary not built)")
        return

    with tempfile.TemporaryDirectory(prefix="hm-hex-test-") as td:
        # 1. Clean smoke cell (N=2: idle, focused_flood, resize, slow_reader) -> MUST PASS with 0 extra PTYs
        ok_json = Path(td) / "hex_ok.json"
        res = subprocess.run(
            [
                sys.executable,
                str(_BENCH_DIR / "run_bench.py"),
                "--backend", "hexomux",
                "--hexomuxd-bin", hexomuxd_bin,
                "--workload-bin", workload_bin,
                "--scale", "2",
                "--workloads", "idle,focused_flood,resize,slow_reader",
                "--duration-secs", "1.5",
                "--wall-timeout-secs", "60",
                "--output", str(ok_json),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=90,
        )
        assert res.returncode == 0, f"expected hexomux smoke pass rc=0, got {res.returncode}\nstderr={res.stderr}"
        data = json.loads(ok_json.read_text(encoding="utf-8"))
        assert data["passed"] is True
        assert len(data["cells"]) == 4
        for cell in data["cells"]:
            assert cell["passed"] is True, f"hexomux cell failed: {cell}"
            assert cell["screen_correctness"]["mismatch_count"] == 0
            assert cell["cleanup"]["cleanup_ok"] is True
            assert cell["focused_input_to_echo"]["sample_count"] > 0
            assert cell["resources"]["total_ptys_peak"] <= 2
            assert isinstance(cell.get("queue_peaks"), dict), f"missing queue_peaks: {cell}"
        print("PASS: test_live_hexomux_smoke (N=2 idle,focused_flood,resize,slow_reader)")

        # 2. Deliberate fault test #1: broken-screen detection on hexomux -> MUST FAIL with row 5 diff
        bad_json = Path(td) / "hex_bad.json"
        res_bad = subprocess.run(
            [
                sys.executable,
                str(_BENCH_DIR / "run_bench.py"),
                "--backend", "hexomux",
                "--hexomuxd-bin", hexomuxd_bin,
                "--workload-bin", workload_bin,
                "--scale", "2",
                "--workloads", "idle",
                "--duration-secs", "1.0",
                "--wall-timeout-secs", "30",
                "--fault-inject", "corrupt-screen",
                "--output", str(bad_json),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=45,
        )
        assert res_bad.returncode == 1, f"expected hexomux broken-screen rc=1, got {res_bad.returncode}"
        bad_data = json.loads(bad_json.read_text(encoding="utf-8"))
        assert bad_data["passed"] is False
        cell0 = bad_data["cells"][0]
        assert cell0["screen_correctness"]["mismatch_count"] >= 1
        assert cell0["screen_correctness"]["mismatches_sample"][0]["row"] == 5
        assert cell0["cleanup"]["cleanup_ok"] is True
        print("PASS: test_hexomux_fault_broken_screen_detection")

        # 3. Deliberate fault test #2: hard wall-clock timeout cleanup on hexomux -> rc=124, 0 leaks
        to_json = Path(td) / "hex_timeout.json"
        t0 = time.monotonic()
        res_to = subprocess.run(
            [
                sys.executable,
                str(_BENCH_DIR / "run_bench.py"),
                "--backend", "hexomux",
                "--hexomuxd-bin", hexomuxd_bin,
                "--workload-bin", workload_bin,
                "--scale", "2",
                "--workloads", "idle",
                "--duration-secs", "30.0",
                "--wall-timeout-secs", "3",
                "--fault-inject", "hang",
                "--output", str(to_json),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=20,
        )
        elapsed = time.monotonic() - t0
        assert res_to.returncode == 124, f"expected hexomux timeout rc=124, got {res_to.returncode}\nstderr={res_to.stderr}"
        assert elapsed < 10.0, f"hexomux timeout cleanup took too long: {elapsed:.2f}s"
        to_data = json.loads(to_json.read_text(encoding="utf-8"))
        assert to_data["timed_out"] is True
        cl = to_data["cells"][0]["cleanup"]
        assert cl["cleanup_ok"] is True, f"hexomux cleanup leaked: {cl}"
        assert cl["server_alive_after_cleanup"] is False
        assert cl["socket_dir_exists_after_cleanup"] is False
        print(f"PASS: test_hexomux_fault_timeout_cleanup (exited rc=124 in {elapsed:.2f}s, 0 leaks)")


def test_committed_qualification_results() -> None:
    raw_dir = _BENCH_DIR / "results" / "raw"
    raw_files = sorted(raw_dir.glob("*.json"))
    assert len(raw_files) == 24, f"expected 24 raw A/B/C qualification shards, found {len(raw_files)}"

    seen: set[tuple[str, int, str]] = set()
    hex_cells = 0
    for rf in raw_files:
        data = json.loads(rf.read_text(encoding="utf-8"))
        assert data["passed"] is True, f"qualification shard failed: {rf.name}"
        assert data["timed_out"] is False, f"qualification shard timed out: {rf.name}"
        assert data["shard_wall_secs"] <= 300.0, f"shard exceeded 5 min target: {rf.name}"
        for cell in data["cells"]:
            assert cell["passed"] is True, f"cell failed in {rf.name}: {cell['workload']}"
            assert cell["screen_correctness"]["mismatch_count"] == 0
            assert cell["cleanup"]["cleanup_ok"] is True
            if cell["backend"] == "hexomux":
                hex_cells += 1
                assert cell["resources"]["total_ptys_peak"] <= int(cell["scale"])
                assert isinstance(cell.get("queue_peaks"), dict)
            seen.add((cell["backend"], int(cell["scale"]), cell["workload"]))

    # Full 3 backends x 5 scales x 8 workloads = 120 unique cells
    assert len(seen) == 120, f"expected 120 unique A/B/C cells, found {len(seen)}"
    assert hex_cells == 40, f"expected 40 hexomux cells, found {hex_cells}"

    summary = _BENCH_DIR / "results" / "SUMMARY.md"
    assert summary.is_file() and summary.stat().st_size > 1000
    print("PASS: test_committed_qualification_results (120 A/B/C cells verified)")


def main() -> int:
    workload_bin = _find_workload_bin()
    test_vt100_decoder()
    test_rust_python_oracle_parity(workload_bin)
    test_committed_baselines_and_budgets()
    test_committed_qualification_results()
    test_live_hexomux_and_fault_injection(workload_bin)
    test_live_tmux_and_fault_injection(workload_bin)
    print("ALL HARNESS TESTS PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
