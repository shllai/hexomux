"""Pluggable multiplexer backends for isolated before/after benchmarks.

Implements:
- `TmuxAttachBackend` (Baseline A: classic tmux attach, 1 PTY + 1 client per terminal)
- `TmuxStreamMuxBackend` (Baseline B: tmux binary `stream-mux`, 1 multiplexed pipe)

HM4 (`hexomux`) implements the same `MuxBackend` interface over Wire Protocol v1 UDS.
"""

from __future__ import annotations

import errno
import fcntl
import json
import os
import pty
import selectors
import shlex
import shutil
import signal
import struct
import subprocess
import tempfile
import termios
import time
import uuid
from abc import ABC, abstractmethod
from dataclasses import dataclass

from .vt100 import VT100Screen

# stream-mux binary framing constants (Frozen Contract A, commit 8f08bb29)
SM_HDR_FMT = ">BII"
SM_HDR_SIZE = 9
SM_OP_OPEN = 0x01
SM_OP_DATA = 0x03
SM_OP_RESIZE = 0x04
SM_OP_CLOSE = 0x05
SM_OP_CREDIT = 0x06
SM_OP_PING = 0x07

SM_OP_HELLO = 0x80
SM_OP_OPENED = 0x81
SM_OP_DATA_OUT = 0x82
SM_OP_CLOSED = 0x83
SM_OP_PONG = 0x84


def _clean_env(tmux_tmpdir: str) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("TMUX", "RK_", "HEXOKIT_", "XK_"))
    }
    env["TMUX_TMPDIR"] = tmux_tmpdir
    env["TERM"] = "xterm-256color"
    return env


def _pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _kill_proc_group(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None:
        return
    pid = proc.pid
    try:
        if proc.poll() is None:
            try:
                os.killpg(pid, signal.SIGTERM)
            except OSError:
                proc.terminate()
    except OSError:
        pass


def _reap_proc_group(proc: subprocess.Popen[bytes] | None, grace: float = 0.5) -> None:
    if proc is None:
        return
    pid = proc.pid
    try:
        if proc.poll() is None:
            try:
                proc.wait(timeout=grace)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(pid, signal.SIGKILL)
                except OSError:
                    proc.kill()
                try:
                    proc.wait(timeout=1.5)
                except subprocess.TimeoutExpired:
                    pass
    except OSError:
        pass


@dataclass
class TerminalSpec:
    term_id: int
    incarnation: int
    command: list[str]
    cols: int
    rows: int


class MuxBackend(ABC):
    """Common interface for Baseline A (tmux-attach), Baseline B (stream-mux), and HM4 (hexomux)."""

    name: str

    def __init__(self, binary_path: str) -> None:
        self.binary_path = binary_path
        # Short tmpdir under /tmp to stay well below macOS 104-byte sun_path limit.
        self.run_tag = uuid.uuid4().hex[:8]
        self.socket_dir = tempfile.mkdtemp(prefix=f"hmb-{self.run_tag}-", dir="/tmp")
        os.chmod(self.socket_dir, 0o700)
        self.socket_name = "s"
        self.env = _clean_env(self.socket_dir)

        self.server_pid: int = 0
        self.screens: dict[int, VT100Screen] = {}
        self.rx_bytes_total: int = 0
        self.rx_bytes_since_mark: int = 0
        self.slow_readers: set[int] = set()
        self.focused_tid: int = 0
        self._cleaned = False

    def mark_measurement_start(self) -> None:
        self.rx_bytes_since_mark = 0

    @abstractmethod
    def start(self, terminals: list[TerminalSpec], focused_tid: int = 0) -> None:
        ...

    @abstractmethod
    def helper_pids(self) -> list[int]:
        ...

    @abstractmethod
    def send_input(self, term_id: int, data: bytes) -> None:
        ...

    @abstractmethod
    def resize_terminal(self, term_id: int, cols: int, rows: int) -> None:
        ...

    @abstractmethod
    def recreate_terminal(self, spec: TerminalSpec) -> float:
        """Kill & respawn terminal `spec.term_id`, attach/open it, return latency in ms."""
        ...

    @abstractmethod
    def set_slow_readers(self, slow_ids: set[int]) -> None:
        ...

    @abstractmethod
    def poll_io(self, timeout_secs: float = 0.01) -> set[int]:
        """Poll and decode available output; return set of term_ids updated."""
        ...

    @abstractmethod
    def cleanup(self) -> dict[str, object]:
        ...


class _TmuxBaseBackend(MuxBackend):
    """Shared private tmux server lifecycle for Baseline A and Baseline B."""

    def _tmux_run(self, *args: str, check: bool = True, timeout: float = 30.0) -> subprocess.CompletedProcess[str]:
        cmd = [self.binary_path, "-L", self.socket_name, "-f", "/dev/null", *args]
        res = subprocess.run(
            cmd,
            env=self.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout,
        )
        if check and res.returncode != 0:
            raise RuntimeError(
                f"tmux {' '.join(args[:4])} failed (rc={res.returncode}): {res.stderr.strip()}"
            )
        return res

    def _create_sessions(self, terminals: list[TerminalSpec]) -> dict[int, str]:
        """Create N isolated 1-window sessions in batched tmux invocations; return {tid: window_id}."""
        if not terminals:
            return {}
        # Batch 24 sessions per invocation to stay fast and safely below ARG_MAX.
        batch_size = 24
        for start_idx in range(0, len(terminals), batch_size):
            batch = terminals[start_idx : start_idx + batch_size]
            args: list[str] = []
            for j, spec in enumerate(batch):
                if j > 0:
                    args.append(";")
                cmd_str = "exec " + " ".join(shlex.quote(a) for a in spec.command)
                args.extend(
                    [
                        "new-session",
                        "-d",
                        "-s",
                        f"t-{spec.term_id}",
                        "-x",
                        str(spec.cols),
                        "-y",
                        str(spec.rows),
                        cmd_str,
                    ]
                )
                if start_idx == 0 and j == 0:
                    args.extend(
                        [
                            ";",
                            "set-option",
                            "-g",
                            "status",
                            "off",
                            ";",
                            "set-option",
                            "-g",
                            "escape-time",
                            "0",
                            ";",
                            "set-option",
                            "-g",
                            "history-limit",
                            "2000",
                            ";",
                            "set-option",
                            "-g",
                            "exit-empty",
                            "off",
                        ]
                    )
            self._tmux_run(*args, timeout=60.0)

        pid_str = self._tmux_run("display-message", "-p", "#{pid}").stdout.strip()
        self.server_pid = int(pid_str)

        out = self._tmux_run("list-windows", "-a", "-F", "#{session_name} #{window_id}").stdout
        wid_map: dict[int, str] = {}
        for line in out.splitlines():
            parts = line.split()
            if len(parts) == 2 and parts[0].startswith("t-"):
                wid_map[int(parts[0][2:])] = parts[1]
        return wid_map

    def _cleanup_tmux_server(self) -> dict[str, object]:
        try:
            self._tmux_run("kill-server", check=False, timeout=5.0)
        except Exception:
            pass

        # Wait briefly for tmux server to exit, then SIGKILL if stubborn.
        if self.server_pid > 0:
            deadline = time.monotonic() + 2.0
            while _pid_alive(self.server_pid) and time.monotonic() < deadline:
                time.sleep(0.05)
            if _pid_alive(self.server_pid):
                try:
                    os.kill(self.server_pid, signal.SIGKILL)
                except OSError:
                    pass
                time.sleep(0.1)

        server_alive_after = _pid_alive(self.server_pid) if self.server_pid > 0 else False

        # Remove isolated TMUX_TMPDIR
        try:
            shutil.rmtree(self.socket_dir, ignore_errors=False)
        except FileNotFoundError:
            pass
        except OSError:
            shutil.rmtree(self.socket_dir, ignore_errors=True)

        socket_dir_exists = os.path.exists(self.socket_dir)
        return {
            "server_pid": self.server_pid,
            "server_alive_after_cleanup": server_alive_after,
            "socket_dir_exists_after_cleanup": socket_dir_exists,
        }


class TmuxAttachBackend(_TmuxBaseBackend):
    """Baseline A: classic tmux attach (N PTYs + N `tmux attach-session` client processes)."""

    name = "tmux-attach"

    def __init__(self, binary_path: str) -> None:
        super().__init__(binary_path)
        self._selector = selectors.DefaultSelector()
        self._master_fds: dict[int, int] = {}
        self._fd_to_tid: dict[int, int] = {}
        self._procs: dict[int, subprocess.Popen[bytes]] = {}
        self._paused_fds: set[int] = set()

    def _attach_one(self, term_id: int, cols: int, rows: int) -> None:
        master_fd, slave_fd = pty.openpty()
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        os.set_blocking(master_fd, False)

        def _setup_ctty() -> None:
            os.setsid()
            try:
                fcntl.ioctl(0, termios.TIOCSCTTY, 0)
            except OSError:
                pass

        proc = subprocess.Popen(
            [
                self.binary_path,
                "-L",
                self.socket_name,
                "-f",
                "/dev/null",
                "attach-session",
                "-t",
                f"t-{term_id}",
            ],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            env=self.env,
            preexec_fn=_setup_ctty,
            close_fds=True,
        )
        os.close(slave_fd)
        self._master_fds[term_id] = master_fd
        self._fd_to_tid[master_fd] = term_id
        self._procs[term_id] = proc
        self.screens[term_id] = VT100Screen(cols=cols, rows=rows)
        self._selector.register(master_fd, selectors.EVENT_READ, term_id)

    def start(self, terminals: list[TerminalSpec], focused_tid: int = 0) -> None:
        self.focused_tid = focused_tid
        self._create_sessions(terminals)
        for spec in terminals:
            self._attach_one(spec.term_id, spec.cols, spec.rows)
        # Drain initial attach handshakes & first screen paints briefly.
        end = time.monotonic() + 0.35
        while time.monotonic() < end:
            self.poll_io(0.02)

    def helper_pids(self) -> list[int]:
        return [p.pid for p in self._procs.values() if p.poll() is None]

    def send_input(self, term_id: int, data: bytes) -> None:
        fd = self._master_fds.get(term_id)
        if fd is None:
            return
        view = memoryview(data)
        sent = 0
        deadline = time.monotonic() + 1.0
        while sent < len(data):
            try:
                n = os.write(fd, view[sent:])
                sent += n
            except BlockingIOError:
                if time.monotonic() > deadline:
                    break
                time.sleep(0.001)
            except OSError:
                break

    def resize_terminal(self, term_id: int, cols: int, rows: int) -> None:
        fd = self._master_fds.get(term_id)
        proc = self._procs.get(term_id)
        if fd is None or proc is None:
            return
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        self.screens[term_id].resize(cols, rows)
        try:
            os.kill(proc.pid, signal.SIGWINCH)
        except OSError:
            pass

    def recreate_terminal(self, spec: TerminalSpec) -> float:
        t0 = time.perf_counter()
        tid = spec.term_id
        # Detach & kill old
        old_fd = self._master_fds.pop(tid, None)
        if old_fd is not None:
            self._paused_fds.discard(old_fd)
            try:
                self._selector.unregister(old_fd)
            except Exception:
                pass
            self._fd_to_tid.pop(old_fd, None)
            try:
                os.close(old_fd)
            except OSError:
                pass
        old_proc = self._procs.pop(tid, None)
        _kill_proc_group(old_proc)
        _reap_proc_group(old_proc, grace=0.3)

        self._tmux_run("kill-session", "-t", f"t-{tid}", check=False, timeout=5.0)
        cmd_str = "exec " + " ".join(shlex.quote(a) for a in spec.command)
        self._tmux_run(
            "new-session",
            "-d",
            "-s",
            f"t-{tid}",
            "-x",
            str(spec.cols),
            "-y",
            str(spec.rows),
            cmd_str,
            timeout=10.0,
        )
        self._attach_one(tid, spec.cols, spec.rows)
        return (time.perf_counter() - t0) * 1000.0

    def set_slow_readers(self, slow_ids: set[int]) -> None:
        self.slow_readers = set(slow_ids)
        for tid, fd in self._master_fds.items():
            if tid in self.slow_readers and fd not in self._paused_fds:
                try:
                    self._selector.unregister(fd)
                    self._paused_fds.add(fd)
                except Exception:
                    pass
            elif tid not in self.slow_readers and fd in self._paused_fds:
                try:
                    self._selector.register(fd, selectors.EVENT_READ, tid)
                    self._paused_fds.discard(fd)
                except Exception:
                    pass

    def _drain_fd(self, fd: int, tid: int, max_bytes: int) -> bool:
        got = False
        read_total = 0
        screen = self.screens.get(tid)
        while read_total < max_bytes:
            try:
                chunk = os.read(fd, min(16384, max_bytes - read_total))
            except BlockingIOError:
                break
            except OSError as exc:
                if exc.errno in (errno.EIO, errno.EBADF):
                    try:
                        self._selector.unregister(fd)
                    except Exception:
                        pass
                break
            if not chunk:
                break
            n = len(chunk)
            read_total += n
            self.rx_bytes_total += n
            self.rx_bytes_since_mark += n
            if screen is not None:
                screen.feed(chunk)
            got = True
        return got

    def poll_io(self, timeout_secs: float = 0.01) -> set[int]:
        updated: set[int] = set()
        # Always prioritize focused terminal first before sleeping in selector.
        f_fd = self._master_fds.get(self.focused_tid)
        if f_fd is not None and f_fd not in self._paused_fds:
            if self._drain_fd(f_fd, self.focused_tid, 65536):
                updated.add(self.focused_tid)
                timeout_secs = 0.0

        events = self._selector.select(timeout=timeout_secs)
        # Process focused FD first if present in selector batch.
        focused_ev = None
        other_evs = []
        for key, _ in events:
            if key.data == self.focused_tid:
                focused_ev = key
            else:
                other_evs.append(key)

        if focused_ev is not None:
            if self._drain_fd(focused_ev.fd, focused_ev.data, 65536):
                updated.add(focused_ev.data)

        for key in other_evs:
            # Cap per-tick background read to 16 KiB so focused terminal is never starved.
            if self._drain_fd(key.fd, key.data, 16384):
                updated.add(key.data)
            # Re-check focused FD intermittently during large 256-terminal bursts.
            if f_fd is not None and f_fd not in self._paused_fds and len(other_evs) > 16:
                if self._drain_fd(f_fd, self.focused_tid, 65536):
                    updated.add(self.focused_tid)
        return updated

    def cleanup(self) -> dict[str, object]:
        if self._cleaned:
            return {}
        self._cleaned = True

        # Signal all attach helpers simultaneously before waiting (fast teardown for N=256).
        for proc in self._procs.values():
            _kill_proc_group(proc)

        for fd in list(self._master_fds.values()):
            try:
                self._selector.unregister(fd)
            except Exception:
                pass
            try:
                os.close(fd)
            except OSError:
                pass
        self._master_fds.clear()
        self._fd_to_tid.clear()
        self._paused_fds.clear()
        try:
            self._selector.close()
        except Exception:
            pass

        for proc in self._procs.values():
            _reap_proc_group(proc, grace=0.25)

        helpers_alive = sum(1 for p in self._procs.values() if _pid_alive(p.pid))
        self._procs.clear()

        report = self._cleanup_tmux_server()
        report["helpers_alive_after_cleanup"] = helpers_alive
        return report


class TmuxStreamMuxBackend(_TmuxBaseBackend):
    """Baseline B: `tmux stream-mux` (single binary multiplexed pipe, commit 8f08bb29)."""

    name = "stream-mux"
    INITIAL_CREDIT = 65536
    CREDIT_BATCH = 8192

    def __init__(self, binary_path: str) -> None:
        super().__init__(binary_path)
        self._mux: subprocess.Popen[bytes] | None = None
        self._rx_buf = bytearray()
        self._tx_buf = bytearray()
        self._selector = selectors.DefaultSelector()
        self._tid_to_sid: dict[int, int] = {}
        self._sid_to_tid: dict[int, int] = {}
        self._next_sid: int = 1
        self._unacked: dict[int, int] = {}
        self._opened_sids: set[int] = set()
        self._closed_sids: dict[int, dict[str, object]] = {}
        self._wid_map: dict[int, str] = {}

    def _queue_frame(self, op: int, sid: int, payload: bytes = b"") -> None:
        self._tx_buf.extend(struct.pack(SM_HDR_FMT, op, sid, len(payload)))
        if payload:
            self._tx_buf.extend(payload)

    def _flush_tx(self, block_until_empty: bool = False) -> None:
        if self._mux is None or self._mux.stdin is None or not self._tx_buf:
            return
        fd = self._mux.stdin.fileno()
        deadline = time.monotonic() + (2.0 if block_until_empty else 0.05)
        while self._tx_buf:
            try:
                n = os.write(fd, self._tx_buf[:65536])
                if n > 0:
                    del self._tx_buf[:n]
            except BlockingIOError:
                if not block_until_empty or time.monotonic() > deadline:
                    break
                # Drain stdout while waiting for stdin space to prevent pipe deadlock.
                self._read_stdout_nonblocking()
                time.sleep(0.001)
            except OSError:
                self._tx_buf.clear()
                break

    def _read_stdout_nonblocking(self) -> int:
        if self._mux is None or self._mux.stdout is None:
            return 0
        fd = self._mux.stdout.fileno()
        got = 0
        while got < 524288:
            try:
                chunk = os.read(fd, 65536)
            except BlockingIOError:
                break
            except OSError:
                break
            if not chunk:
                break
            self._rx_buf.extend(chunk)
            got += len(chunk)
        return got

    def _dispatch_rx(self) -> set[int]:
        updated: set[int] = set()
        buf = self._rx_buf
        off = 0
        n = len(buf)
        focused_sid = self._tid_to_sid.get(self.focused_tid, -1)

        # Parse all complete frames in buffer; prioritize focused stream data first.
        focused_chunks: list[bytes] = []
        bg_chunks: list[tuple[int, int, bytes]] = []

        while n - off >= SM_HDR_SIZE:
            op, sid, plen = struct.unpack_from(SM_HDR_FMT, buf, off)
            if n - off < SM_HDR_SIZE + plen:
                break
            payload = bytes(buf[off + SM_HDR_SIZE : off + SM_HDR_SIZE + plen])
            off += SM_HDR_SIZE + plen

            if op == SM_OP_DATA_OUT:
                self.rx_bytes_total += plen
                self.rx_bytes_since_mark += plen
                if sid == focused_sid:
                    focused_chunks.append(payload)
                else:
                    tid = self._sid_to_tid.get(sid)
                    if tid is not None:
                        bg_chunks.append((sid, tid, payload))
            elif op == SM_OP_OPENED:
                self._opened_sids.add(sid)
            elif op == SM_OP_CLOSED:
                try:
                    info = json.loads(payload.decode("utf-8"))
                except Exception:
                    info = {"raw": payload.decode("utf-8", errors="replace")}
                self._closed_sids[sid] = info
            elif op == SM_OP_HELLO:
                try:
                    hello = json.loads(payload.decode("utf-8"))
                    if isinstance(hello.get("pid"), int):
                        self.server_pid = hello["pid"]
                except Exception:
                    pass

        if off > 0:
            del buf[:off]

        # Decode focused stream FIRST for minimal receiver latency overhead.
        if focused_chunks:
            f_screen = self.screens.get(self.focused_tid)
            total_f = 0
            for ch in focused_chunks:
                if f_screen is not None:
                    f_screen.feed(ch)
                total_f += len(ch)
            updated.add(self.focused_tid)
            if self.focused_tid not in self.slow_readers:
                self._unacked[focused_sid] = self._unacked.get(focused_sid, 0) + total_f
                if self._unacked[focused_sid] >= self.CREDIT_BATCH:
                    self._queue_frame(
                        SM_OP_CREDIT,
                        focused_sid,
                        struct.pack(">I", self._unacked[focused_sid]),
                    )
                    self._unacked[focused_sid] = 0

        for sid, tid, ch in bg_chunks:
            screen = self.screens.get(tid)
            if screen is not None:
                screen.feed(ch)
                updated.add(tid)
            if tid not in self.slow_readers:
                self._unacked[sid] = self._unacked.get(sid, 0) + len(ch)
                if self._unacked[sid] >= self.CREDIT_BATCH:
                    self._queue_frame(
                        SM_OP_CREDIT,
                        sid,
                        struct.pack(">I", self._unacked[sid]),
                    )
                    self._unacked[sid] = 0

        self._flush_tx(block_until_empty=False)
        return updated

    def start(self, terminals: list[TerminalSpec], focused_tid: int = 0) -> None:
        self.focused_tid = focused_tid
        self._wid_map = self._create_sessions(terminals)
        self._mux = subprocess.Popen(
            [self.binary_path, "-L", self.socket_name, "-f", "/dev/null", "stream-mux"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=self.env,
            start_new_session=True,
            close_fds=True,
        )
        assert self._mux.stdin is not None and self._mux.stdout is not None
        os.set_blocking(self._mux.stdout.fileno(), False)
        os.set_blocking(self._mux.stdin.fileno(), False)
        self._selector.register(self._mux.stdout.fileno(), selectors.EVENT_READ, "stdout")

        # Wait for OP_HELLO
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            self.poll_io(0.05)
            if self.server_pid > 0:
                break

        # Open all streams in small batches while draining stdout so pipes never stall.
        expected_sids: set[int] = set()
        for idx, spec in enumerate(terminals):
            sid = self._next_sid
            self._next_sid += 1
            self._tid_to_sid[spec.term_id] = sid
            self._sid_to_tid[sid] = spec.term_id
            self._unacked[sid] = 0
            self.screens[spec.term_id] = VT100Screen(cols=spec.cols, rows=spec.rows)
            wid = self._wid_map[spec.term_id]
            payload = json.dumps(
                {
                    "window_id": wid,
                    "cols": spec.cols,
                    "rows": spec.rows,
                    "isolate": True,
                    "term": "xterm-256color",
                    "initial_credit": self.INITIAL_CREDIT,
                }
            ).encode("utf-8")
            self._queue_frame(SM_OP_OPEN, sid, payload)
            expected_sids.add(sid)
            if (idx + 1) % 32 == 0:
                self._flush_tx(block_until_empty=True)
                self._read_stdout_nonblocking()
                self._dispatch_rx()

        self._flush_tx(block_until_empty=True)

        open_deadline = time.monotonic() + 15.0
        while not expected_sids.issubset(self._opened_sids) and time.monotonic() < open_deadline:
            self.poll_io(0.02)

        missing = expected_sids - self._opened_sids
        if missing:
            raise RuntimeError(
                f"stream-mux failed to open {len(missing)}/{len(terminals)} streams "
                f"(closed={list(self._closed_sids.items())[:5]})"
            )

    def helper_pids(self) -> list[int]:
        if self._mux is not None and self._mux.poll() is None:
            return [self._mux.pid]
        return []

    def send_input(self, term_id: int, data: bytes) -> None:
        sid = self._tid_to_sid.get(term_id)
        if sid is None:
            return
        self._queue_frame(SM_OP_DATA, sid, data)
        self._flush_tx(block_until_empty=True)

    def resize_terminal(self, term_id: int, cols: int, rows: int) -> None:
        sid = self._tid_to_sid.get(term_id)
        if sid is None:
            return
        self.screens[term_id].resize(cols, rows)
        self._queue_frame(SM_OP_RESIZE, sid, struct.pack(">HH", cols, rows))
        self._flush_tx(block_until_empty=True)

    def recreate_terminal(self, spec: TerminalSpec) -> float:
        t0 = time.perf_counter()
        tid = spec.term_id
        old_sid = self._tid_to_sid.pop(tid, None)
        if old_sid is not None:
            self._sid_to_tid.pop(old_sid, None)
            self._unacked.pop(old_sid, None)
            self._queue_frame(SM_OP_CLOSE, old_sid)
            self._flush_tx(block_until_empty=True)

        self._tmux_run("kill-session", "-t", f"t-{tid}", check=False, timeout=5.0)
        cmd_str = "exec " + " ".join(shlex.quote(a) for a in spec.command)
        wid = self._tmux_run(
            "new-session",
            "-d",
            "-s",
            f"t-{tid}",
            "-x",
            str(spec.cols),
            "-y",
            str(spec.rows),
            "-P",
            "-F",
            "#{window_id}",
            cmd_str,
            timeout=10.0,
        ).stdout.strip()
        self._wid_map[tid] = wid

        new_sid = self._next_sid
        self._next_sid += 1
        self._tid_to_sid[tid] = new_sid
        self._sid_to_tid[new_sid] = tid
        self._unacked[new_sid] = 0
        self.screens[tid] = VT100Screen(cols=spec.cols, rows=spec.rows)

        payload = json.dumps(
            {
                "window_id": wid,
                "cols": spec.cols,
                "rows": spec.rows,
                "isolate": True,
                "term": "xterm-256color",
                "initial_credit": self.INITIAL_CREDIT,
            }
        ).encode("utf-8")
        self._queue_frame(SM_OP_OPEN, new_sid, payload)
        self._flush_tx(block_until_empty=True)

        deadline = time.monotonic() + 5.0
        while new_sid not in self._opened_sids and time.monotonic() < deadline:
            self.poll_io(0.01)
        if new_sid not in self._opened_sids:
            raise RuntimeError(f"stream-mux timed out reopening churned terminal {tid}")
        return (time.perf_counter() - t0) * 1000.0

    def set_slow_readers(self, slow_ids: set[int]) -> None:
        prev_slow = self.slow_readers
        self.slow_readers = set(slow_ids)
        # Replenish accumulated credit for any streams that just resumed normal speed.
        resumed = prev_slow - self.slow_readers
        for tid in resumed:
            sid = self._tid_to_sid.get(tid)
            if sid is not None:
                # Replenish full initial credit window to unblock paused stream immediately.
                add = max(self._unacked.get(sid, 0), self.INITIAL_CREDIT)
                self._queue_frame(SM_OP_CREDIT, sid, struct.pack(">I", add))
                self._unacked[sid] = 0
        self._flush_tx(block_until_empty=True)

    def poll_io(self, timeout_secs: float = 0.01) -> set[int]:
        self._flush_tx(block_until_empty=False)
        if self._read_stdout_nonblocking() > 0:
            return self._dispatch_rx()
        events = self._selector.select(timeout=timeout_secs)
        if events:
            self._read_stdout_nonblocking()
            return self._dispatch_rx()
        return set()

    def cleanup(self) -> dict[str, object]:
        if self._cleaned:
            return {}
        self._cleaned = True

        if self._mux is not None:
            try:
                if self._mux.stdin and not self._mux.stdin.closed:
                    self._mux.stdin.close()
            except OSError:
                pass
            _kill_proc_group(self._mux)
            _reap_proc_group(self._mux, grace=0.5)
            helpers_alive = 1 if _pid_alive(self._mux.pid) else 0
            try:
                if self._mux.stdout:
                    self._mux.stdout.close()
                if self._mux.stderr:
                    self._mux.stderr.close()
            except OSError:
                pass
        else:
            helpers_alive = 0

        try:
            self._selector.close()
        except Exception:
            pass

        report = self._cleanup_tmux_server()
        report["helpers_alive_after_cleanup"] = helpers_alive
        return report
