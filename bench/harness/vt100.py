"""Fast, streaming ANSI/VT100 terminal screen decoder (Python 3 stdlib only).

Handles all escape sequences emitted by tmux (`tty.c`) and `stream-mux`,
including pending-wrap (xenl), DECSTBM scroll regions, alternate screen
switching (?1049h/?1049l), REP (CSI b), IL/DL/SU/SD/ICH/DCH/ECH, and
escape sequences split across arbitrary read() boundaries.
"""

from __future__ import annotations

import re

# Matches complete escape sequences, control chars, or runs of printable bytes.
_TOKEN_RE = re.compile(
    rb"\x1b\[([0-?]*)([ -/]*)([@-~])"  # 1,2,3: CSI
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"  # OSC (complete)
    rb"|\x1bP[^\x1b]*\x1b\\"  # DCS (complete)
    rb"|\x1b[()*+][ -~]"  # Charset designation (3 bytes)
    rb"|\x1b([@-Z\\-_=>78])"  # 4: 2-byte ESC
    rb"|([\r\n\x0b\x0c\x08\x09\x07\x0e\x0f\x00])"  # 5: C0 control
    rb"|([^\x00-\x1f]+)"  # 6: printable text run
)


def _find_incomplete_tail(data: bytes, pos: int) -> int:
    """Return index where an incomplete trailing escape sequence starts, or len(data)."""
    n = len(data)
    if pos >= n:
        return n
    if data[pos] != 0x1B:
        return n
    rem = n - pos
    if rem == 1:
        return pos
    nxt = data[pos + 1]
    if nxt == ord("["):
        # CSI continues until final byte in 0x40..=0x7E
        for i in range(pos + 2, n):
            b = data[i]
            if 0x40 <= b <= 0x7E:
                return n
        return pos
    if nxt == ord("]") or nxt == ord("P"):
        # OSC ends with BEL (0x07) or ST (ESC \), DCS ends with ST
        if nxt == ord("]"):
            if b"\x07" in data[pos + 2 :] or b"\x1b\\" in data[pos + 2 :]:
                return n
            return pos
        if b"\x1b\\" in data[pos + 2 :]:
            return n
        return pos
    if nxt in (ord("("), ord(")"), ord("*"), ord("+")):
        return pos if rem < 3 else n
    return n


class VT100Screen:
    """2D character grid tracking ANSI/VT100 terminal state."""

    __slots__ = (
        "cols",
        "rows",
        "lines",
        "cx",
        "cy",
        "pending_wrap",
        "scroll_top",
        "scroll_bottom",
        "last_char",
        "saved_cursor",
        "_alt_saved",
        "_in_alt",
        "_pending",
        "bytes_fed",
    )

    def __init__(self, cols: int = 80, rows: int = 24) -> None:
        self.cols = cols
        self.rows = rows
        self.lines: list[bytearray] = [bytearray(b" " * cols) for _ in range(rows)]
        self.cx = 0
        self.cy = 0
        self.pending_wrap = False
        self.scroll_top = 0
        self.scroll_bottom = rows - 1
        self.last_char = 0x20
        self.saved_cursor = (0, 0)
        self._alt_saved: tuple[list[bytearray], int, int, bool] | None = None
        self._in_alt = False
        self._pending = b""
        self.bytes_fed = 0

    def reset(self) -> None:
        self.lines = [bytearray(b" " * self.cols) for _ in range(self.rows)]
        self.cx = 0
        self.cy = 0
        self.pending_wrap = False
        self.scroll_top = 0
        self.scroll_bottom = self.rows - 1
        self.last_char = 0x20
        self.saved_cursor = (0, 0)
        self._alt_saved = None
        self._in_alt = False

    def resize(self, cols: int, rows: int) -> None:
        new_lines: list[bytearray] = []
        for r in range(rows):
            if r < len(self.lines):
                old = self.lines[r]
                if len(old) >= cols:
                    new_lines.append(bytearray(old[:cols]))
                else:
                    new_lines.append(bytearray(old + b" " * (cols - len(old))))
            else:
                new_lines.append(bytearray(b" " * cols))
        self.cols = cols
        self.rows = rows
        self.lines = new_lines
        self.cx = min(self.cx, max(0, cols - 1))
        self.cy = min(self.cy, max(0, rows - 1))
        self.pending_wrap = False
        self.scroll_top = 0
        self.scroll_bottom = max(0, rows - 1)

    def row_text(self, row: int) -> str:
        if 0 <= row < self.rows:
            return self.lines[row].decode("ascii", errors="replace").rstrip()
        return ""

    def row_exact(self, row: int) -> str:
        if 0 <= row < self.rows:
            return self.lines[row].decode("ascii", errors="replace")
        return ""

    def snapshot_lines(self) -> list[str]:
        return [ln.decode("ascii", errors="replace").rstrip() for ln in self.lines]

    def snapshot_exact(self) -> list[str]:
        return [ln.decode("ascii", errors="replace") for ln in self.lines]

    def _scroll_up(self, count: int = 1) -> None:
        top = self.scroll_top
        bot = self.scroll_bottom
        if top > bot:
            return
        span = bot - top + 1
        count = min(count, span)
        cols = self.cols
        del self.lines[top : top + count]
        for _ in range(count):
            self.lines.insert(bot - count + 1, bytearray(b" " * cols))

    def _scroll_down(self, count: int = 1) -> None:
        top = self.scroll_top
        bot = self.scroll_bottom
        if top > bot:
            return
        span = bot - top + 1
        count = min(count, span)
        cols = self.cols
        del self.lines[bot - count + 1 : bot + 1]
        for _ in range(count):
            self.lines.insert(top, bytearray(b" " * cols))

    def _linefeed(self) -> None:
        self.pending_wrap = False
        if self.cy == self.scroll_bottom:
            self._scroll_up(1)
        elif self.cy < self.rows - 1:
            self.cy += 1

    def _reverse_index(self) -> None:
        self.pending_wrap = False
        if self.cy == self.scroll_top:
            self._scroll_down(1)
        elif self.cy > 0:
            self.cy -= 1

    def _write_text(self, txt: bytes) -> None:
        cols = self.cols
        n = len(txt)
        off = 0
        while off < n:
            if self.pending_wrap:
                self.cx = 0
                self._linefeed()
            rem = cols - self.cx
            take = min(rem, n - off)
            self.lines[self.cy][self.cx : self.cx + take] = txt[off : off + take]
            self.last_char = txt[off + take - 1]
            self.cx += take
            off += take
            if self.cx >= cols:
                self.cx = cols - 1
                self.pending_wrap = True

    def _parse_params(self, raw: bytes) -> list[int]:
        if not raw:
            return []
        out: list[int] = []
        for part in raw.split(b";"):
            if not part:
                out.append(0)
            else:
                # Ignore sub-parameters separated by ':'
                head = part.split(b":", 1)[0]
                try:
                    out.append(int(head))
                except ValueError:
                    out.append(0)
        return out

    def _handle_csi(self, params_raw: bytes, inter: bytes, final: bytes) -> None:
        # Private DEC sequences (? prefix)
        if params_raw.startswith(b"?"):
            if final in (b"h", b"l"):
                enable = final == b"h"
                nums = self._parse_params(params_raw[1:])
                for num in nums:
                    if num in (1049, 1047, 47):
                        if enable and not self._in_alt:
                            self._alt_saved = (
                                [bytearray(ln) for ln in self.lines],
                                self.cx,
                                self.cy,
                                self.pending_wrap,
                            )
                            self.lines = [
                                bytearray(b" " * self.cols) for _ in range(self.rows)
                            ]
                            self.cx = 0
                            self.cy = 0
                            self.pending_wrap = False
                            self._in_alt = True
                        elif not enable and self._in_alt:
                            if self._alt_saved is not None:
                                saved_lines, scx, scy, spw = self._alt_saved
                                self.lines = saved_lines
                                self.cx = min(scx, self.cols - 1)
                                self.cy = min(scy, self.rows - 1)
                                self.pending_wrap = spw
                                self._alt_saved = None
                            self._in_alt = False
            return

        if inter or params_raw.startswith((b">", b"<", b"=")):
            return

        p = self._parse_params(params_raw)
        p0 = p[0] if len(p) >= 1 else 0
        p1 = p[1] if len(p) >= 2 else 0

        if final in (b"H", b"f"):
            row = (p0 if p0 > 0 else 1) - 1
            col = (p1 if p1 > 0 else 1) - 1
            self.cy = max(0, min(self.rows - 1, row))
            self.cx = max(0, min(self.cols - 1, col))
            self.pending_wrap = False
        elif final == b"A":
            self.cy = max(self.scroll_top if self.cy >= self.scroll_top else 0, self.cy - max(1, p0))
            self.pending_wrap = False
        elif final == b"B":
            lim = self.scroll_bottom if self.cy <= self.scroll_bottom else self.rows - 1
            self.cy = min(lim, self.cy + max(1, p0))
            self.pending_wrap = False
        elif final == b"C":
            self.cx = min(self.cols - 1, self.cx + max(1, p0))
            self.pending_wrap = False
        elif final == b"D":
            self.cx = max(0, self.cx - max(1, p0))
            self.pending_wrap = False
        elif final == b"E":
            self.cx = 0
            self.cy = min(self.rows - 1, self.cy + max(1, p0))
            self.pending_wrap = False
        elif final == b"F":
            self.cx = 0
            self.cy = max(0, self.cy - max(1, p0))
            self.pending_wrap = False
        elif final in (b"G", b"`"):
            self.cx = max(0, min(self.cols - 1, (p0 if p0 > 0 else 1) - 1))
            self.pending_wrap = False
        elif final == b"d":
            self.cy = max(0, min(self.rows - 1, (p0 if p0 > 0 else 1) - 1))
            self.pending_wrap = False
        elif final == b"K":
            self.pending_wrap = False
            ln = self.lines[self.cy]
            if p0 == 0:
                ln[self.cx : self.cols] = b" " * (self.cols - self.cx)
            elif p0 == 1:
                ln[0 : self.cx + 1] = b" " * (self.cx + 1)
            elif p0 == 2:
                ln[0 : self.cols] = b" " * self.cols
        elif final == b"J":
            self.pending_wrap = False
            if p0 == 0:
                self.lines[self.cy][self.cx : self.cols] = b" " * (self.cols - self.cx)
                for r in range(self.cy + 1, self.rows):
                    self.lines[r][:] = b" " * self.cols
            elif p0 == 1:
                for r in range(0, self.cy):
                    self.lines[r][:] = b" " * self.cols
                self.lines[self.cy][0 : self.cx + 1] = b" " * (self.cx + 1)
            elif p0 in (2, 3):
                for r in range(self.rows):
                    self.lines[r][:] = b" " * self.cols
        elif final == b"X":
            n = max(1, p0)
            end = min(self.cols, self.cx + n)
            self.lines[self.cy][self.cx : end] = b" " * (end - self.cx)
        elif final == b"P":
            self.pending_wrap = False
            n = min(max(1, p0), self.cols - self.cx)
            ln = self.lines[self.cy]
            del ln[self.cx : self.cx + n]
            ln.extend(b" " * n)
        elif final == b"@":
            self.pending_wrap = False
            n = min(max(1, p0), self.cols - self.cx)
            ln = self.lines[self.cy]
            ln[self.cx : self.cx] = b" " * n
            del ln[self.cols :]
        elif final == b"L":
            self.pending_wrap = False
            if self.scroll_top <= self.cy <= self.scroll_bottom:
                n = min(max(1, p0), self.scroll_bottom - self.cy + 1)
                del self.lines[self.scroll_bottom - n + 1 : self.scroll_bottom + 1]
                for _ in range(n):
                    self.lines.insert(self.cy, bytearray(b" " * self.cols))
        elif final == b"M":
            self.pending_wrap = False
            if self.scroll_top <= self.cy <= self.scroll_bottom:
                n = min(max(1, p0), self.scroll_bottom - self.cy + 1)
                del self.lines[self.cy : self.cy + n]
                for _ in range(n):
                    self.lines.insert(self.scroll_bottom - n + 1, bytearray(b" " * self.cols))
        elif final == b"S":
            self._scroll_up(max(1, p0))
        elif final == b"T":
            self._scroll_down(max(1, p0))
        elif final == b"b":
            n = max(1, min(p0 if p0 > 0 else 1, self.cols * self.rows))
            self._write_text(bytes([self.last_char]) * n)
        elif final == b"r":
            top = (p0 if p0 > 0 else 1) - 1
            bot = (p1 if p1 > 0 else self.rows) - 1
            top = max(0, min(self.rows - 1, top))
            bot = max(0, min(self.rows - 1, bot))
            if top < bot:
                self.scroll_top = top
                self.scroll_bottom = bot
            else:
                self.scroll_top = 0
                self.scroll_bottom = self.rows - 1
            self.cx = 0
            self.cy = 0
            self.pending_wrap = False
        elif final == b"s":
            self.saved_cursor = (self.cx, self.cy)
        elif final == b"u":
            self.cx = min(self.cols - 1, self.saved_cursor[0])
            self.cy = min(self.rows - 1, self.saved_cursor[1])
            self.pending_wrap = False

    def feed(self, chunk: bytes) -> None:
        if not chunk:
            return
        self.bytes_fed += len(chunk)
        data = self._pending + chunk if self._pending else chunk
        self._pending = b""

        pos = 0
        n = len(data)
        for m in _TOKEN_RE.finditer(data):
            if m.start() > pos:
                # If an incomplete escape sequence starts at `pos`, buffer it for the next feed().
                if data[pos] == 0x1B and _find_incomplete_tail(data, pos) == pos:
                    if (n - pos) < 4096:
                        self._pending = data[pos:]
                    return
            pos = m.end()

            txt = m.group(6)
            if txt is not None:
                self._write_text(txt)
                continue

            ctrl = m.group(5)
            if ctrl is not None:
                b = ctrl[0]
                if b == 0x0D:  # CR
                    self.cx = 0
                    self.pending_wrap = False
                elif b in (0x0A, 0x0B, 0x0C):  # LF/VT/FF
                    self._linefeed()
                elif b == 0x08:  # BS
                    self.pending_wrap = False
                    if self.cx > 0:
                        self.cx -= 1
                elif b == 0x09:  # TAB
                    self.pending_wrap = False
                    self.cx = min(self.cols - 1, ((self.cx // 8) + 1) * 8)
                continue

            csi_final = m.group(3)
            if csi_final is not None:
                self._handle_csi(m.group(1), m.group(2), csi_final)
                continue

            esc2 = m.group(4)
            if esc2 is not None:
                if esc2 == b"M":
                    self._reverse_index()
                elif esc2 == b"D":
                    self._linefeed()
                elif esc2 == b"E":
                    self.cx = 0
                    self._linefeed()
                elif esc2 == b"7":
                    self.saved_cursor = (self.cx, self.cy)
                elif esc2 == b"8":
                    self.cx = min(self.cols - 1, self.saved_cursor[0])
                    self.cy = min(self.rows - 1, self.saved_cursor[1])
                    self.pending_wrap = False
                elif esc2 == b"c":
                    self.reset()

        if pos < n:
            tail_start = _find_incomplete_tail(data, pos)
            if tail_start < n and (n - tail_start) < 4096:
                self._pending = data[tail_start:]
