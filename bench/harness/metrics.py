"""Process, resource, latency, and hardware metrics collection (Linux /proc + macOS fallback)."""

from __future__ import annotations

import math
import os
import platform
import resource
import subprocess
import sys
import time
from dataclasses import dataclass, field

_IS_LINUX = sys.platform.startswith("linux")
_CLK_TCK = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100


def read_proc_cpu_secs(pid: int) -> float | None:
    if pid <= 0:
        return None
    if _IS_LINUX:
        try:
            with open(f"/proc/{pid}/stat", "rb") as f:
                data = f.read()
            rparen = data.rfind(b")")
            if rparen == -1:
                return None
            fields = data[rparen + 2 :].split()
            utime = int(fields[11])
            stime = int(fields[12])
            return (utime + stime) / float(_CLK_TCK)
        except OSError:
            return None
    # macOS fallback via ps
    try:
        out = subprocess.check_output(
            ["ps", "-o", "cputime=", "-p", str(pid)],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        if not out:
            return None
        # Format: MM:SS.ss or HH:MM:SS
        parts = out.split(":")
        if len(parts) == 2:
            return float(parts[0]) * 60.0 + float(parts[1])
        if len(parts) == 3:
            return float(parts[0]) * 3600.0 + float(parts[1]) * 60.0 + float(parts[2])
    except Exception:
        return None
    return None


def read_proc_rss_mib(pid: int) -> float:
    if pid <= 0:
        return 0.0
    if _IS_LINUX:
        try:
            with open(f"/proc/{pid}/status", "r", encoding="utf-8") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        kb = int(line.split()[1])
                        return kb / 1024.0
        except OSError:
            return 0.0
        return 0.0
    try:
        out = subprocess.check_output(
            ["ps", "-o", "rss=", "-p", str(pid)],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        return int(out) / 1024.0 if out else 0.0
    except Exception:
        return 0.0


def read_proc_fds_and_ptys(pid: int) -> tuple[int, int]:
    """Return (open_fd_count, master_pty_count) for pid."""
    if pid <= 0:
        return 0, 0
    if _IS_LINUX:
        fd_dir = f"/proc/{pid}/fd"
        try:
            entries = os.listdir(fd_dir)
        except OSError:
            return 0, 0
        ptys = 0
        for name in entries:
            try:
                target = os.readlink(f"{fd_dir}/{name}")
                if target == "/dev/ptmx":
                    ptys += 1
            except OSError:
                pass
        return len(entries), ptys
    # macOS fallback via lsof
    try:
        out = subprocess.check_output(
            ["lsof", "-p", str(pid), "-Fn"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
        fds = 0
        ptys = 0
        for line in out.splitlines():
            if line.startswith("n"):
                fds += 1
                if "/dev/ptmx" in line or "/dev/ttys" in line:
                    ptys += 1
        return fds, ptys
    except Exception:
        return 0, 0


def read_system_pty_count() -> int | None:
    if _IS_LINUX:
        try:
            with open("/proc/sys/kernel/pty/nr", "r", encoding="utf-8") as f:
                return int(f.read().strip())
        except OSError:
            return None
    return None


def compute_percentiles(samples_ms: list[float]) -> dict[str, float | int | None]:
    n = len(samples_ms)
    if n == 0:
        return {
            "sample_count": 0,
            "min_ms": None,
            "mean_ms": None,
            "p50_ms": None,
            "p95_ms": None,
            "p99_ms": None,
            "max_ms": None,
        }
    s = sorted(samples_ms)

    def pct(p: float) -> float:
        idx = min(n - 1, max(0, math.ceil(p * n) - 1))
        return round(s[idx], 3)

    return {
        "sample_count": n,
        "min_ms": round(s[0], 3),
        "mean_ms": round(sum(s) / n, 3),
        "p50_ms": pct(0.50),
        "p95_ms": pct(0.95),
        "p99_ms": pct(0.99),
        "max_ms": round(s[-1], 3),
    }


@dataclass
class ResourceTracker:
    """Samples server, helper(s), and receiver CPU, RSS, FDs, and PTYs over a run."""

    server_pid: int
    helper_pids_fn: object  # callable returning list[int]
    receiver_pid: int = field(default_factory=os.getpid)

    _t0: float = 0.0
    _prev_t: float = 0.0
    _prev_srv_cpu: float = 0.0
    _prev_rcv_cpu: float = 0.0
    _prev_helper_cpu: dict[int, float] = field(default_factory=dict)

    srv_cpu_total: float = 0.0
    hlp_cpu_total: float = 0.0
    rcv_cpu_total: float = 0.0

    srv_cpu_peaks: list[float] = field(default_factory=list)
    hlp_cpu_peaks: list[float] = field(default_factory=list)
    rcv_cpu_peaks: list[float] = field(default_factory=list)

    srv_rss_samples: list[float] = field(default_factory=list)
    hlp_rss_samples: list[float] = field(default_factory=list)
    rcv_rss_samples: list[float] = field(default_factory=list)

    srv_fd_peak: int = 0
    hlp_fd_peak: int = 0
    rcv_fd_peak: int = 0

    pane_pty_peak: int = 0
    client_pty_peak: int = 0
    total_pty_peak: int = 0

    def _helper_pids(self) -> list[int]:
        return list(self.helper_pids_fn())  # type: ignore[operator]

    def start(self) -> None:
        now = time.monotonic()
        self._t0 = now
        self._prev_t = now
        self._prev_srv_cpu = read_proc_cpu_secs(self.server_pid) or 0.0
        self._prev_rcv_cpu = read_proc_cpu_secs(self.receiver_pid) or 0.0
        self._prev_helper_cpu = {}
        for pid in self._helper_pids():
            c = read_proc_cpu_secs(pid)
            if c is not None:
                self._prev_helper_cpu[pid] = c
        self.sample_resources_only()

    def sample_resources_only(self) -> None:
        srv_rss = read_proc_rss_mib(self.server_pid)
        srv_fds, pane_ptys = read_proc_fds_and_ptys(self.server_pid)

        hlp_rss = 0.0
        hlp_fds = 0
        for pid in self._helper_pids():
            hlp_rss += read_proc_rss_mib(pid)
            fds, _ = read_proc_fds_and_ptys(pid)
            hlp_fds += fds

        rcv_rss = read_proc_rss_mib(self.receiver_pid)
        rcv_fds, client_ptys = read_proc_fds_and_ptys(self.receiver_pid)

        self.srv_rss_samples.append(srv_rss)
        self.hlp_rss_samples.append(hlp_rss)
        self.rcv_rss_samples.append(rcv_rss)

        self.srv_fd_peak = max(self.srv_fd_peak, srv_fds)
        self.hlp_fd_peak = max(self.hlp_fd_peak, hlp_fds)
        self.rcv_fd_peak = max(self.rcv_fd_peak, rcv_fds)

        self.pane_pty_peak = max(self.pane_pty_peak, pane_ptys)
        self.client_pty_peak = max(self.client_pty_peak, client_ptys)
        self.total_pty_peak = max(self.total_pty_peak, pane_ptys + client_ptys)

    def sample(self) -> None:
        now = time.monotonic()
        dt = max(1e-6, now - self._prev_t)

        srv_c = read_proc_cpu_secs(self.server_pid)
        if srv_c is not None:
            ds = max(0.0, srv_c - self._prev_srv_cpu)
            self.srv_cpu_total += ds
            self.srv_cpu_peaks.append(100.0 * ds / dt)
            self._prev_srv_cpu = srv_c

        rcv_c = read_proc_cpu_secs(self.receiver_pid)
        if rcv_c is not None:
            dr = max(0.0, rcv_c - self._prev_rcv_cpu)
            self.rcv_cpu_total += dr
            self.rcv_cpu_peaks.append(100.0 * dr / dt)
            self._prev_rcv_cpu = rcv_c

        dh_total = 0.0
        live_helpers = self._helper_pids()
        new_map: dict[int, float] = {}
        for pid in live_helpers:
            hc = read_proc_cpu_secs(pid)
            if hc is not None:
                prev = self._prev_helper_cpu.get(pid, 0.0)
                dh_total += max(0.0, hc - prev)
                new_map[pid] = hc
        self._prev_helper_cpu = new_map
        self.hlp_cpu_total += dh_total
        self.hlp_cpu_peaks.append(100.0 * dh_total / dt)

        self._prev_t = now
        self.sample_resources_only()

    def finish(self) -> dict[str, object]:
        self.sample()
        elapsed = max(1e-6, time.monotonic() - self._t0)

        def avg(vals: list[float]) -> float:
            return round(sum(vals) / len(vals), 2) if vals else 0.0

        def peak(vals: list[float]) -> float:
            return round(max(vals), 2) if vals else 0.0

        srv_avg_cpu = round(100.0 * self.srv_cpu_total / elapsed, 2)
        hlp_avg_cpu = round(100.0 * self.hlp_cpu_total / elapsed, 2)
        rcv_avg_cpu = round(100.0 * self.rcv_cpu_total / elapsed, 2)

        return {
            "elapsed_secs": round(elapsed, 3),
            "server_cpu_pct_avg": srv_avg_cpu,
            "server_cpu_pct_peak": peak(self.srv_cpu_peaks),
            "server_cpu_secs": round(self.srv_cpu_total, 4),
            "helper_cpu_pct_avg": hlp_avg_cpu,
            "helper_cpu_pct_peak": peak(self.hlp_cpu_peaks),
            "helper_cpu_secs": round(self.hlp_cpu_total, 4),
            "receiver_cpu_pct_avg": rcv_avg_cpu,
            "receiver_cpu_pct_peak": peak(self.rcv_cpu_peaks),
            "receiver_cpu_secs": round(self.rcv_cpu_total, 4),
            "helper_plus_receiver_cpu_pct_avg": round(hlp_avg_cpu + rcv_avg_cpu, 2),
            "server_rss_mib_avg": avg(self.srv_rss_samples),
            "server_rss_mib_peak": peak(self.srv_rss_samples),
            "helper_rss_mib_avg": avg(self.hlp_rss_samples),
            "helper_rss_mib_peak": peak(self.hlp_rss_samples),
            "receiver_rss_mib_avg": avg(self.rcv_rss_samples),
            "receiver_rss_mib_peak": peak(self.rcv_rss_samples),
            "mux_total_rss_mib_peak": round(
                peak(self.srv_rss_samples) + peak(self.hlp_rss_samples), 2
            ),
            "server_fds_peak": self.srv_fd_peak,
            "helper_fds_peak": self.hlp_fd_peak,
            "receiver_fds_peak": self.rcv_fd_peak,
            "pane_ptys_peak": self.pane_pty_peak,
            "client_ptys_peak": self.client_pty_peak,
            "total_ptys_peak": self.total_pty_peak,
        }


def collect_hardware_metadata(tmux_a_bin: str | None = None, tmux_b_bin: str | None = None) -> dict[str, object]:
    meta: dict[str, object] = {
        "captured_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "platform": platform.platform(),
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
        "cpu_count_logical": os.cpu_count(),
        "python_version": platform.python_version(),
    }

    if _IS_LINUX:
        try:
            with open("/proc/cpuinfo", "r", encoding="utf-8") as f:
                for line in f:
                    if line.startswith("model name"):
                        meta["cpu_model"] = line.split(":", 1)[1].strip()
                        break
        except OSError:
            pass
        try:
            with open("/proc/meminfo", "r", encoding="utf-8") as f:
                for line in f:
                    if line.startswith("MemTotal:"):
                        kb = int(line.split()[1])
                        meta["memory_total_gib"] = round(kb / (1024.0 * 1024.0), 2)
                        break
        except OSError:
            pass
        try:
            with open("/proc/sys/kernel/pty/max", "r", encoding="utf-8") as f:
                meta["kernel_pty_max"] = int(f.read().strip())
        except OSError:
            pass
    else:
        try:
            meta["cpu_model"] = subprocess.check_output(
                ["sysctl", "-n", "machdep.cpu.brand_string"], text=True
            ).strip()
        except Exception:
            pass

    nofile_soft, nofile_hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    meta["rlimit_nofile"] = [nofile_soft, nofile_hard]

    def probe_bin(path: str | None) -> dict[str, str] | None:
        if not path:
            return None
        info = {"path": path}
        try:
            out = subprocess.check_output([path, "-V"], stderr=subprocess.STDOUT, text=True).strip()
            info["version"] = out
        except Exception as exc:
            info["version"] = f"error: {exc}"
        return info

    if tmux_a_bin:
        meta["baseline_a_tmux_attach"] = probe_bin(tmux_a_bin)
    if tmux_b_bin:
        meta["baseline_b_stream_mux"] = probe_bin(tmux_b_bin)

    try:
        meta["rustc_version"] = subprocess.check_output(["rustc", "--version"], text=True).strip()
    except Exception:
        pass
    try:
        meta["hexomux_git_sha"] = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True
        ).strip()
    except Exception:
        pass

    return meta
