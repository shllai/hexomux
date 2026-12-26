"""Frozen deterministic workload specifications and shard definitions."""

from __future__ import annotations

from dataclasses import dataclass

BASE_SEED = 20260401
DEFAULT_COLS = 80
DEFAULT_ROWS = 24
DEFAULT_DURATION_SECS = 6.0
DEFAULT_WALL_TIMEOUT_SECS = 360

ALL_WORKLOADS: tuple[str, ...] = (
    "idle",
    "one_active",
    "all_logs",
    "all_tui",
    "focused_flood",
    "churn",
    "resize",
    "slow_reader",
)

SHARDS: dict[str, tuple[str, ...]] = {
    "steady": ("idle", "one_active", "all_logs", "all_tui"),
    "stress": ("focused_flood", "churn", "resize", "slow_reader"),
    "all": ALL_WORKLOADS,
}

RESIZE_SCHEDULE: tuple[tuple[int, int], ...] = (
    (100, 30),
    (64, 18),
    (80, 24),
)


@dataclass(frozen=True)
class WorkloadSpec:
    name: str
    seed: int
    cols: int
    rows: int
    duration_secs: float
    echo_hz: float
    active_rate_hz: float
    burst_every_ms: int = 0
    burst_lines: int = 0
    churn_interval_secs: float = 1.5
    slow_reader_fraction: float = 0.125


def get_workload_spec(name: str, duration_secs: float = DEFAULT_DURATION_SECS) -> WorkloadSpec:
    if name not in ALL_WORKLOADS:
        raise ValueError(f"unknown workload: {name!r} (expected one of {ALL_WORKLOADS})")
    idx = ALL_WORKLOADS.index(name)
    seed = BASE_SEED + idx * 1009

    if name == "idle":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=15.0,
            active_rate_hz=0.0,
        )
    if name == "one_active":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=15.0,
            active_rate_hz=200.0,
        )
    if name == "all_logs":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=15.0,
            active_rate_hz=15.0,
        )
    if name == "all_tui":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=15.0,
            active_rate_hz=4.0,
        )
    if name == "focused_flood":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=20.0,
            active_rate_hz=25.0,
            burst_every_ms=1000,
            burst_lines=15,
        )
    if name == "churn":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=15.0,
            active_rate_hz=2.0,
            churn_interval_secs=1.5,
        )
    if name == "resize":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=15.0,
            active_rate_hz=0.0,
        )
    if name == "slow_reader":
        return WorkloadSpec(
            name=name,
            seed=seed,
            cols=DEFAULT_COLS,
            rows=DEFAULT_ROWS,
            duration_secs=duration_secs,
            echo_hz=15.0,
            active_rate_hz=20.0,
            slow_reader_fraction=0.125,
        )
    raise AssertionError(f"unhandled workload: {name}")


def slow_reader_ids(scale: int) -> set[int]:
    if scale <= 1:
        return {0}
    count = max(1, scale // 8)
    # Deterministically pick evenly spaced non-focused terminal IDs (never 0).
    step = max(1, (scale - 1) // count)
    ids: set[int] = set()
    tid = 1
    while len(ids) < count and tid < scale:
        ids.add(tid)
        tid += step
    return ids


def churn_batch_size(scale: int) -> int:
    if scale <= 1:
        return 1
    return max(1, min(8, scale // 8))
