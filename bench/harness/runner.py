"""Benchmark cell & shard runner with wall-clock timeout, fault injection, and leak checks."""

from __future__ import annotations

import os
import signal
import time
from dataclasses import dataclass

from .backends import (
    HexoMuxBackend,
    MuxBackend,
    TerminalSpec,
    TmuxAttachBackend,
    TmuxStreamMuxBackend,
)
from .metrics import ResourceTracker, compute_percentiles, read_system_pty_count
from .oracle import (
    Mismatch,
    parse_latest_log_seq,
    parse_latest_tui_seq,
    verify_idle_screen,
    verify_log_screen,
    verify_resize_screen,
    verify_tui_screen,
)
from .workloads import (
    DEFAULT_WALL_TIMEOUT_SECS,
    RESIZE_SCHEDULE,
    WorkloadSpec,
    churn_batch_size,
    get_workload_spec,
    slow_reader_ids,
)


class WallTimeoutError(RuntimeError):
    """Raised when a cell or shard exceeds its hard wall-clock timeout."""


def _now_epoch_ms() -> int:
    return int(time.time() * 1000)


def _expected_emit_ms(
    start_epoch_ms: int,
    seq: int,
    rate_hz: float,
    burst_every_ms: int = 0,
    burst_lines: int = 0,
) -> float:
    if rate_hz <= 0.0:
        return float(start_epoch_ms)
    if burst_every_ms > 0 and burst_lines > 0:
        reg_per_period = max(1, int(round(rate_hz * burst_every_ms / 1000.0)))
        period_total = reg_per_period + burst_lines
        period_idx = seq // period_total
        rem = seq % period_total
        if rem < reg_per_period:
            return start_epoch_ms + period_idx * burst_every_ms + rem * (1000.0 / rate_hz)
        return float(start_epoch_ms + (period_idx + 1) * burst_every_ms)
    return start_epoch_ms + seq * (1000.0 / rate_hz)


def _workload_cmd(
    workload_bin: str,
    mode: str,
    seed: int,
    term_id: int,
    incarnation: int,
    cols: int,
    rows: int,
    rate_hz: float = 0.0,
    duration_ms: int = 6000,
    start_epoch_ms: int = 0,
    burst_every_ms: int = 0,
    burst_lines: int = 0,
    corrupt_row: int | None = None,
) -> list[str]:
    cmd = [
        workload_bin,
        "--mode",
        mode,
        "--seed",
        str(seed),
        "--term-id",
        str(term_id),
        "--incarnation",
        str(incarnation),
        "--cols",
        str(cols),
        "--rows",
        str(rows),
        "--rate-hz",
        f"{rate_hz:.3f}",
        "--duration-ms",
        str(duration_ms),
        "--start-epoch-ms",
        str(start_epoch_ms),
    ]
    if burst_every_ms > 0 and burst_lines > 0:
        cmd.extend(["--burst-every-ms", str(burst_every_ms), "--burst-lines", str(burst_lines)])
    if corrupt_row is not None:
        cmd.extend(["--fault-corrupt-row", str(corrupt_row)])
    return cmd


def make_backend(backend_name: str, binary_path: str) -> MuxBackend:
    if backend_name == "tmux-attach":
        return TmuxAttachBackend(binary_path)
    if backend_name == "stream-mux":
        return TmuxStreamMuxBackend(binary_path)
    if backend_name == "hexomux":
        return HexoMuxBackend(binary_path)
    raise ValueError(f"unsupported backend: {backend_name!r}")


@dataclass
class RunConfig:
    backend_name: str
    binary_path: str
    workload_bin: str
    scale: int
    workload_name: str
    duration_secs: float = 6.0
    wall_timeout_secs: int = DEFAULT_WALL_TIMEOUT_SECS
    fault_inject: str | None = None  # None | "corrupt-screen" | "hang"


def _build_initial_specs(
    cfg: RunConfig,
    spec: WorkloadSpec,
    start_epoch_ms: int,
) -> tuple[list[TerminalSpec], dict[int, str], dict[int, int]]:
    """Return (terminal_specs, tid->mode, tid->incarnation)."""
    specs: list[TerminalSpec] = []
    modes: dict[int, str] = {}
    incs: dict[int, int] = {}
    dur_ms = int(spec.duration_secs * 1000)

    # Corrupt deterministic terminal on deliberate broken-screen fault test.
    corrupt_tid = (cfg.scale - 1) if cfg.fault_inject == "corrupt-screen" else -1

    for tid in range(cfg.scale):
        inc = 0
        c_row = 5 if tid == corrupt_tid else None

        if cfg.fault_inject == "hang":
            # Deliberate stubborn child that ignores SIGTERM to test SIGKILL timeout cleanup.
            cmd = ["sh", "-c", 'trap "" TERM; exec sleep 120']
            mode = "hang"
        elif spec.name == "idle":
            mode = "echo" if tid == 0 else "idle"
            cmd = _workload_cmd(
                cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                duration_ms=dur_ms, corrupt_row=c_row,
            )
        elif spec.name == "one_active":
            if cfg.scale == 1:
                mode = "log"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    rate_hz=spec.active_rate_hz, duration_ms=dur_ms,
                    start_epoch_ms=start_epoch_ms, corrupt_row=c_row,
                )
            elif tid == 0:
                mode = "echo"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    duration_ms=dur_ms, corrupt_row=c_row,
                )
            elif tid == 1:
                mode = "log"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    rate_hz=spec.active_rate_hz, duration_ms=dur_ms,
                    start_epoch_ms=start_epoch_ms, corrupt_row=c_row,
                )
            else:
                mode = "idle"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    duration_ms=dur_ms, corrupt_row=c_row,
                )
        elif spec.name in ("all_logs", "focused_flood", "slow_reader"):
            if cfg.scale > 1 and tid == 0:
                mode = "echo"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    duration_ms=dur_ms, corrupt_row=c_row,
                )
            else:
                mode = "log"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    rate_hz=spec.active_rate_hz, duration_ms=dur_ms,
                    start_epoch_ms=start_epoch_ms,
                    burst_every_ms=spec.burst_every_ms,
                    burst_lines=spec.burst_lines,
                    corrupt_row=c_row,
                )
        elif spec.name == "all_tui":
            mode = "echo-tui" if tid == 0 else "tui"
            cmd = _workload_cmd(
                cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                rate_hz=spec.active_rate_hz, duration_ms=dur_ms,
                start_epoch_ms=start_epoch_ms, corrupt_row=c_row,
            )
        elif spec.name == "churn":
            if cfg.scale > 1 and tid == 0:
                mode = "echo"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    duration_ms=dur_ms, corrupt_row=c_row,
                )
            else:
                mode = "tui"
                cmd = _workload_cmd(
                    cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                    rate_hz=spec.active_rate_hz, duration_ms=dur_ms,
                    start_epoch_ms=start_epoch_ms, corrupt_row=c_row,
                )
        elif spec.name == "resize":
            mode = "resize"
            cmd = _workload_cmd(
                cfg.workload_bin, mode, spec.seed, tid, inc, spec.cols, spec.rows,
                duration_ms=dur_ms, corrupt_row=c_row,
            )
        else:
            raise ValueError(f"unhandled workload: {spec.name}")

        specs.append(TerminalSpec(tid, inc, cmd, spec.cols, spec.rows))
        modes[tid] = mode
        incs[tid] = inc

    return specs, modes, incs


def run_cell(cfg: RunConfig) -> dict[str, object]:
    """Execute a single (backend, scale, workload) cell with strict timeout and cleanup."""
    spec = get_workload_spec(cfg.workload_name, duration_secs=cfg.duration_secs)
    t_cell_start = time.monotonic()
    deadline = t_cell_start + cfg.wall_timeout_secs
    pty_before = read_system_pty_count()

    # Install hard SIGALRM timeout for Unix safety.
    prev_handler = signal.getsignal(signal.SIGALRM)

    def _on_alarm(_signum: int, _frame: object) -> None:
        raise WallTimeoutError(
            f"wall timeout ({cfg.wall_timeout_secs}s) exceeded for "
            f"{cfg.backend_name} N={cfg.scale} {cfg.workload_name}"
        )

    signal.signal(signal.SIGALRM, _on_alarm)
    signal.alarm(max(1, int(cfg.wall_timeout_secs)))

    backend = make_backend(cfg.backend_name, cfg.binary_path)
    cleanup_report: dict[str, object] = {}

    try:
        # Synchronized start epoch so all N workloads begin emitting together after attach.
        setup_margin_ms = 1200 + cfg.scale * 22
        start_epoch_ms = _now_epoch_ms() + setup_margin_ms
        if cfg.fault_inject == "hang":
            setup_margin_ms = 200
            start_epoch_ms = _now_epoch_ms()

        init_specs, modes, incs = _build_initial_specs(cfg, spec, start_epoch_ms)
        t_setup0 = time.monotonic()
        backend.start(init_specs, focused_tid=0)
        setup_secs = round(time.monotonic() - t_setup0, 3)

        if cfg.fault_inject == "hang":
            # Block until hard wall-clock SIGALRM fires to verify timeout cleanup.
            while True:
                backend.poll_io(0.05)

        has_echo = modes[0] in ("echo", "echo-tui", "resize")
        echo_row = 1 if modes[0] == "resize" else 0

        # Wait until focused terminal (and idle/resize initial frames) are ready before starting probes.
        ready_deadline = min(deadline, time.monotonic() + 8.0 + cfg.scale * 0.04)
        while time.monotonic() < ready_deadline:
            backend.poll_io(0.01)
            f_row = backend.screens[0].row_text(echo_row)
            focused_ready = (
                (not has_echo)
                or ("ECHO_READY" in f_row)
                or ("ECHO_RSZ" in f_row)
            )
            if spec.name == "idle":
                all_ready = all(
                    "END:" in backend.screens[t].row_text(spec.rows - 1)
                    for t in range(cfg.scale)
                )
                if focused_ready and all_ready:
                    break
            elif spec.name == "resize":
                all_ready = all(
                    "END:RSZ:" in backend.screens[t].row_exact(spec.rows - 1)
                    for t in range(cfg.scale)
                )
                if focused_ready and all_ready:
                    break
            else:
                if focused_ready and _now_epoch_ms() >= start_epoch_ms:
                    break

        # Actual measurement start
        actual_start_epoch_ms = max(start_epoch_ms, _now_epoch_ms())
        backend.mark_measurement_start()
        tracker = ResourceTracker(
            server_pid=backend.server_pid,
            helper_pids_fn=backend.helper_pids,
        )
        tracker.start()

        # Activate slow readers if slow_reader workload
        slow_ids: set[int] = set()
        if spec.name == "slow_reader":
            slow_ids = slow_reader_ids(cfg.scale)
            backend.set_slow_readers(slow_ids)

        echo_samples_ms: list[float] = []
        echo_missed = 0
        echo_seq = 0
        inflight_token: str | None = None
        inflight_send_ns: int = 0
        echo_interval = (1.0 / spec.echo_hz) if spec.echo_hz > 0 else 0.1
        next_echo_t = time.monotonic()

        # Freshness tracking across non-focused active terminals
        neighbor_freshness_samples_ms: list[float] = []
        worst_neighbor_freshness_ms = 0.0
        worst_neighbor_tid: int | None = None
        next_sample_t = time.monotonic() + 0.5

        # Churn state
        churn_latencies_ms: list[float] = []
        churn_ops = 0
        churn_cursor = 1 if cfg.scale > 1 else 0
        next_churn_t = time.monotonic() + spec.churn_interval_secs
        churn_start_epochs: dict[int, int] = {t: start_epoch_ms for t in range(cfg.scale)}

        # Resize state
        resize_step_idx = 0
        resize_mismatches: list[Mismatch] = []
        resize_frames_verified = 0
        current_cols, current_rows = spec.cols, spec.rows
        next_resize_t = time.monotonic() + (spec.duration_secs / (len(RESIZE_SCHEDULE) + 1))

        if spec.name == "resize":
            # Verify initial 80x24 screen across all N terminals before first resize.
            for t in range(cfg.scale):
                mm = verify_resize_screen(
                    backend.screens[t], spec.seed, t, incs[t], current_cols, current_rows, expected_seq=0
                )
                resize_mismatches.extend(mm)
                resize_frames_verified += 1

        # Main steady-state measurement loop
        meas_start_t = time.monotonic()
        meas_end_t = meas_start_t + spec.duration_secs

        while time.monotonic() < meas_end_t:
            now_t = time.monotonic()
            if now_t >= deadline:
                raise WallTimeoutError(f"wall timeout reached during measurement")

            # 1. Focused interactive keystroke probes (1 in-flight at a time)
            if has_echo:
                if inflight_token is None and now_t >= next_echo_t:
                    echo_seq += 1
                    inflight_token = f"P{echo_seq:04x}"
                    inflight_send_ns = time.perf_counter_ns()
                    backend.send_input(0, f"{inflight_token}\n".encode("ascii"))
                    next_echo_t = now_t + echo_interval
                elif inflight_token is not None:
                    # Check timeout for current probe
                    if (time.perf_counter_ns() - inflight_send_ns) > 2_000_000_000:
                        echo_missed += 1
                        inflight_token = None

            # 2. Poll IO (focused terminal prioritized inside backend)
            updated = backend.poll_io(0.004)
            if has_echo and inflight_token is not None and (0 in updated):
                row_txt = backend.screens[0].row_text(echo_row)
                if f"ECHO_ACK {inflight_token}" in row_txt:
                    rtt_ms = (time.perf_counter_ns() - inflight_send_ns) / 1_000_000.0
                    echo_samples_ms.append(rtt_ms)
                    inflight_token = None

            # 3. Periodic resource & neighbor freshness sampling (every 500ms)
            if now_t >= next_sample_t:
                tracker.sample()
                next_sample_t = now_t + 0.5
                now_ms = _now_epoch_ms()
                if spec.name in ("one_active", "all_logs", "all_tui", "focused_flood", "churn", "slow_reader"):
                    for tid in range(cfg.scale):
                        if tid == 0 and cfg.scale > 1:
                            continue
                        if tid in slow_ids:
                            continue
                        m = modes[tid]
                        if m == "log":
                            seq = parse_latest_log_seq(backend.screens[tid])
                            if seq is not None:
                                emit = _expected_emit_ms(
                                    churn_start_epochs[tid],
                                    seq,
                                    spec.active_rate_hz,
                                    spec.burst_every_ms,
                                    spec.burst_lines,
                                )
                                lag = max(0.0, now_ms - emit)
                                neighbor_freshness_samples_ms.append(lag)
                                if lag > worst_neighbor_freshness_ms:
                                    worst_neighbor_freshness_ms = lag
                                    worst_neighbor_tid = tid
                        elif m in ("tui", "echo-tui"):
                            seq = parse_latest_tui_seq(backend.screens[tid])
                            if seq is not None:
                                emit = _expected_emit_ms(
                                    churn_start_epochs[tid], seq, spec.active_rate_hz
                                )
                                lag = max(0.0, now_ms - emit)
                                neighbor_freshness_samples_ms.append(lag)
                                if lag > worst_neighbor_freshness_ms:
                                    worst_neighbor_freshness_ms = lag
                                    worst_neighbor_tid = tid

            # 4. Churn schedule
            if spec.name == "churn" and now_t >= next_churn_t and (meas_end_t - now_t) > 1.0:
                next_churn_t = now_t + spec.churn_interval_secs
                batch = churn_batch_size(cfg.scale)
                rem_ms = max(1200, int((meas_end_t - time.monotonic()) * 1000))
                for _ in range(batch):
                    tid = churn_cursor
                    if cfg.scale > 1:
                        churn_cursor = 1 + (churn_cursor % (cfg.scale - 1))
                    incs[tid] += 1
                    new_start_ms = _now_epoch_ms()
                    churn_start_epochs[tid] = new_start_ms
                    c_row = 5 if (cfg.fault_inject == "corrupt-screen" and tid == cfg.scale - 1) else None
                    cmd = _workload_cmd(
                        cfg.workload_bin,
                        "tui",
                        spec.seed,
                        tid,
                        incs[tid],
                        spec.cols,
                        spec.rows,
                        rate_hz=spec.active_rate_hz,
                        duration_ms=rem_ms,
                        start_epoch_ms=new_start_ms,
                        corrupt_row=c_row,
                    )
                    modes[tid] = "tui"
                    lat_ms = backend.recreate_terminal(
                        TerminalSpec(tid, incs[tid], cmd, spec.cols, spec.rows)
                    )
                    churn_latencies_ms.append(lat_ms)
                    churn_ops += 1
                    # Keep focused echo probe detection responsive between individual churn ops.
                    upd_c = backend.poll_io(0.0)
                    if has_echo and inflight_token is not None and (0 in upd_c or True):
                        if f"ECHO_ACK {inflight_token}" in backend.screens[0].row_text(echo_row):
                            rtt_ms = (time.perf_counter_ns() - inflight_send_ns) / 1_000_000.0
                            echo_samples_ms.append(rtt_ms)
                            inflight_token = None

            # 5. Resize schedule
            if (
                spec.name == "resize"
                and resize_step_idx < len(RESIZE_SCHEDULE)
                and now_t >= next_resize_t
            ):
                new_cols, new_rows = RESIZE_SCHEDULE[resize_step_idx]
                resize_step_idx += 1
                next_resize_t = now_t + (spec.duration_secs / (len(RESIZE_SCHEDULE) + 1))

                # Cancel any in-flight echo while resizing row geometry
                inflight_token = None
                for tid in range(cfg.scale):
                    backend.resize_terminal(tid, new_cols, new_rows)
                current_cols, current_rows = new_cols, new_rows

                # Brief settle so tmux delivers SIGWINCH to every pane PTY
                settle_end = time.monotonic() + (0.12 + cfg.scale * 0.002)
                while time.monotonic() < settle_end:
                    backend.poll_io(0.01)

                # Trigger every pane workload to query kernel `stty size` and redraw
                for tid in range(cfg.scale):
                    backend.send_input(tid, b"R\n")

                # Wait for all N terminals to render the new geometry frame
                wait_end = min(deadline, time.monotonic() + 6.0 + cfg.scale * 0.03)
                tag = f":S{resize_step_idx:03d}:{new_cols}x{new_rows}"
                while time.monotonic() < wait_end:
                    backend.poll_io(0.01)
                    if all(
                        tag in backend.screens[t].row_exact(new_rows - 1)
                        for t in range(cfg.scale)
                    ):
                        break

                for tid in range(cfg.scale):
                    mm = verify_resize_screen(
                        backend.screens[tid],
                        spec.seed,
                        tid,
                        incs[tid],
                        new_cols,
                        new_rows,
                        expected_seq=resize_step_idx,
                    )
                    resize_mismatches.extend(mm)
                    resize_frames_verified += 1

        # Finish resource accounting for steady-state measurement window
        res_metrics = tracker.finish()
        meas_elapsed = float(res_metrics["elapsed_secs"])
        rx_bytes_meas = backend.rx_bytes_since_mark
        rx_bytes_per_sec = round(rx_bytes_meas / max(1e-6, meas_elapsed), 2)

        # Resume any paused slow readers so all N terminals drain to their final DONE sentinel
        if slow_ids:
            backend.set_slow_readers(set())

        # Quiesce phase: drain remaining output until all active workloads show DONE sentinel
        quiesce_deadline = min(deadline, time.monotonic() + 8.0 + cfg.scale * 0.04)
        while time.monotonic() < quiesce_deadline:
            backend.poll_io(0.015)
            if has_echo and inflight_token is not None:
                if f"ECHO_ACK {inflight_token}" in backend.screens[0].row_text(echo_row):
                    rtt_ms = (time.perf_counter_ns() - inflight_send_ns) / 1_000_000.0
                    echo_samples_ms.append(rtt_ms)
                    inflight_token = None

            all_done = True
            for tid in range(cfg.scale):
                m = modes[tid]
                if m == "log":
                    if not any(
                        "DONE:LOG" in backend.screens[tid].row_text(r)
                        for r in range(backend.screens[tid].rows)
                    ):
                        all_done = False
                        break
                elif m in ("tui", "echo-tui"):
                    if ":DONE:" not in backend.screens[tid].row_text(backend.screens[tid].rows - 1):
                        all_done = False
                        break
            if all_done and inflight_token is None:
                break

        # Complete any remaining resize steps if measurement window ended before last step
        while spec.name == "resize" and resize_step_idx < len(RESIZE_SCHEDULE):
            new_cols, new_rows = RESIZE_SCHEDULE[resize_step_idx]
            resize_step_idx += 1
            for tid in range(cfg.scale):
                backend.resize_terminal(tid, new_cols, new_rows)
            current_cols, current_rows = new_cols, new_rows
            settle_end = time.monotonic() + (0.12 + cfg.scale * 0.002)
            while time.monotonic() < settle_end:
                backend.poll_io(0.01)
            for tid in range(cfg.scale):
                backend.send_input(tid, b"R\n")
            wait_end = min(deadline, time.monotonic() + 6.0 + cfg.scale * 0.03)
            tag = f":S{resize_step_idx:03d}:{new_cols}x{new_rows}"
            while time.monotonic() < wait_end:
                backend.poll_io(0.01)
                if all(tag in backend.screens[t].row_exact(new_rows - 1) for t in range(cfg.scale)):
                    break
            for tid in range(cfg.scale):
                mm = verify_resize_screen(
                    backend.screens[tid], spec.seed, tid, incs[tid], new_cols, new_rows,
                    expected_seq=resize_step_idx,
                )
                resize_mismatches.extend(mm)
                resize_frames_verified += 1

        # Full N-terminal screen correctness verification
        mismatches: list[Mismatch] = list(resize_mismatches)
        terminals_passed = 0
        frames_verified = resize_frames_verified

        for tid in range(cfg.scale):
            scr = backend.screens[tid]
            m = modes[tid]
            t_mm: list[Mismatch] = []
            if m == "idle":
                t_mm = verify_idle_screen(scr, spec.seed, tid, incs[tid], is_echo=False)
                frames_verified += 1
            elif m == "echo":
                t_mm = verify_idle_screen(scr, spec.seed, tid, incs[tid], is_echo=True)
                frames_verified += 1
            elif m == "log":
                t_mm, _ = verify_log_screen(scr, spec.seed, tid, incs[tid], require_done=True)
                frames_verified += 1
            elif m == "tui":
                t_mm, _ = verify_tui_screen(
                    scr, spec.seed, tid, incs[tid], echo_reserve_row0=False, require_done=True
                )
                frames_verified += 1
            elif m == "echo-tui":
                t_mm, _ = verify_tui_screen(
                    scr, spec.seed, tid, incs[tid], echo_reserve_row0=True, require_done=True
                )
                frames_verified += 1
            elif m == "resize":
                t_mm = verify_resize_screen(
                    scr, spec.seed, tid, incs[tid], current_cols, current_rows,
                    expected_seq=resize_step_idx,
                )
                frames_verified += 1

            if not t_mm:
                terminals_passed += 1
            else:
                mismatches.extend(t_mm)

        echo_stats = compute_percentiles(echo_samples_ms)
        echo_stats["missed"] = echo_missed
        if has_echo and echo_stats["sample_count"] == 0:
            mismatches.append(Mismatch(0, echo_row, "zero_echo_samples", ">=1 echo sample", "0"))

        freshness_stats = compute_percentiles(neighbor_freshness_samples_ms)

        screen_passed = (
            len(mismatches) == 0
            and terminals_passed == cfg.scale
            and echo_missed == 0
        )

        # Capture backend-specific queue/staging peaks before teardown
        queue_peaks = backend.queue_peaks()

        # Teardown & leak check
        cleanup_report = backend.cleanup()
        if queue_peaks is None:
            queue_peaks = backend.queue_peaks()
        pty_after = read_system_pty_count()
        cleanup_ok = (
            not cleanup_report.get("server_alive_after_cleanup", False)
            and not cleanup_report.get("socket_dir_exists_after_cleanup", False)
            and cleanup_report.get("helpers_alive_after_cleanup", 0) == 0
        )

        total_wall_secs = round(time.monotonic() - t_cell_start, 3)

        return {
            "backend": cfg.backend_name,
            "scale": cfg.scale,
            "workload": cfg.workload_name,
            "seed": spec.seed,
            "geometry": f"{spec.cols}x{spec.rows}",
            "offered_rate_hz": spec.active_rate_hz,
            "echo_rate_hz": spec.echo_hz if has_echo else 0.0,
            "duration_secs_target": spec.duration_secs,
            "setup_secs": setup_secs,
            "total_wall_secs": total_wall_secs,
            "timed_out": False,
            "passed": bool(screen_passed and cleanup_ok),
            "resources": res_metrics,
            "throughput": {
                "rx_bytes_measured": rx_bytes_meas,
                "rx_bytes_total": backend.rx_bytes_total,
                "rx_bytes_per_sec": rx_bytes_per_sec,
                "rx_bytes_per_sec_per_terminal": round(rx_bytes_per_sec / max(1, cfg.scale), 2),
            },
            "focused_input_to_echo": echo_stats,
            "neighbor_freshness": {
                "worst_ms": round(worst_neighbor_freshness_ms, 3),
                "worst_term_id": worst_neighbor_tid,
                "p50_ms": freshness_stats["p50_ms"],
                "p95_ms": freshness_stats["p95_ms"],
                "p99_ms": freshness_stats["p99_ms"],
                "sample_count": freshness_stats["sample_count"],
            },
            "churn": {
                "operations": churn_ops,
                "latency": compute_percentiles(churn_latencies_ms),
            },
            "queue_peaks": queue_peaks,
            "screen_correctness": {
                "passed": screen_passed,
                "terminals_checked": cfg.scale,
                "terminals_passed": terminals_passed,
                "frames_verified": frames_verified,
                "mismatch_count": len(mismatches),
                "mismatches_sample": [m.to_dict() for m in mismatches[:10]],
            },
            "cleanup": {
                **cleanup_report,
                "cleanup_ok": cleanup_ok,
                "system_pty_before": pty_before,
                "system_pty_after": pty_after,
            },
        }
    except WallTimeoutError as exc:
        cleanup_report = backend.cleanup()
        cleanup_ok = (
            not cleanup_report.get("server_alive_after_cleanup", False)
            and not cleanup_report.get("socket_dir_exists_after_cleanup", False)
            and cleanup_report.get("helpers_alive_after_cleanup", 0) == 0
        )
        return {
            "backend": cfg.backend_name,
            "scale": cfg.scale,
            "workload": cfg.workload_name,
            "seed": spec.seed,
            "total_wall_secs": round(time.monotonic() - t_cell_start, 3),
            "timed_out": True,
            "error": str(exc),
            "passed": False,
            "cleanup": {
                **cleanup_report,
                "cleanup_ok": cleanup_ok,
            },
        }
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGALRM, prev_handler)
        if not backend._cleaned:
            backend.cleanup()
