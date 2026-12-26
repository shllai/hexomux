"""Deterministic screen correctness oracle matching `hexomux-bench-workload` bit-for-bit."""

from __future__ import annotations

import re
from dataclasses import dataclass

from .vt100 import VT100Screen

ALPHABET = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-_"
MASK64 = 0xFFFFFFFFFFFFFFFF
MASK32 = 0xFFFFFFFF

_LOG_LINE_RE = re.compile(r"^L T(\d{4}) I(\d{2}) S(\d{7}) ([A-Za-z0-9_-]{36}) H([0-9a-f]{8})$")
_LOG_DONE_RE = re.compile(r"^DONE:LOG T(\d{4}) I(\d{2}) S(\d{7}) H([0-9a-f]{8})$")
_TUI_END_RE = re.compile(r"^END:TUI:(\d{4}):(\d{2}):F(\d{6})(?::DONE)?:H=([0-9a-f]{8})$")
_RSZ_END_RE = re.compile(r"END:RSZ:(\d{4}):(\d{2}):S(\d{3}):(\d+)x(\d+)")


def splitmix64(state: int) -> tuple[int, int]:
    state = (state + 0x9E3779B97F4A7C15) & MASK64
    z = state
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & MASK64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & MASK64
    return state, (z ^ (z >> 31)) & MASK64


def fnv1a_32(data: bytes) -> int:
    h = 0x811C9DC5
    for b in data:
        h ^= b
        h = (h * 0x01000193) & MASK32
    return h


def gen_payload(seed: int, salt1: int, salt2: int, length: int) -> str:
    st = (
        (seed & MASK64)
        ^ ((salt1 * 0xD6E8FEB86659FD93) & MASK64)
        ^ ((salt2 * 0xA5A3564E27F8862D) & MASK64)
    ) & MASK64
    chars: list[str] = []
    while len(chars) < length:
        st, val = splitmix64(st)
        for _ in range(10):
            if len(chars) >= length:
                break
            chars.append(ALPHABET[val & 63])
            val >>= 6
    return "".join(chars)


def _fit(s: str, max_len: int) -> str:
    return s[:max_len] if len(s) > max_len else s


def expected_idle_rows(
    seed: int, term_id: int, inc: int, cols: int, rows: int, is_echo: bool = False
) -> list[str]:
    out: list[str] = []
    max_w = max(0, cols - 1)
    if is_echo:
        out.append(_fit(f"ECHO_READY T{term_id:04d} I{inc:02d} S={seed & MASK32:08x} G={cols}x{rows}", max_w))
    else:
        base = f"IDLE T{term_id:04d} I{inc:02d} S={seed & MASK32:08x} G={cols}x{rows}"
        out.append(_fit(f"{base} H={fnv1a_32(base.encode()):08x}", max_w))

    payload_len = max(0, cols - 16)
    for r in range(1, max(1, rows - 1)):
        p = gen_payload(seed, term_id * 1000 + inc, r, payload_len)
        rbody = f"R{r:02d} {p}"
        out.append(_fit(f"{rbody} H={fnv1a_32(rbody.encode()):08x}", max_w))

    if rows >= 2:
        if is_echo:
            footer = f"END:ECHO:{term_id:04d}:{inc:02d}:READY"
        else:
            sh = fnv1a_32("\n".join(out).encode())
            footer = f"END:IDLE:{term_id:04d}:{inc:02d}:{cols}x{rows}:H={sh:08x}"
        out.append(_fit(footer, max_w))
    return out


def expected_log_line(seed: int, term_id: int, inc: int, seq: int) -> str:
    payload = gen_payload(seed, (term_id << 16) | inc, seq, 36)
    body = f"L T{term_id:04d} I{inc:02d} S{seq:07d} {payload}"
    h = fnv1a_32(body.encode())
    return f"{body} H{h:08x}"


def expected_log_done(term_id: int, inc: int, final_seq: int) -> str:
    body = f"DONE:LOG T{term_id:04d} I{inc:02d} S{final_seq:07d}"
    return f"{body} H{fnv1a_32(body.encode()):08x}"


def expected_tui_rows(
    seed: int,
    term_id: int,
    inc: int,
    seq: int,
    cols: int,
    rows: int,
    done: bool,
    echo_reserve_row0: bool = False,
) -> list[tuple[int, str]]:
    start_row = 1 if echo_reserve_row0 else 0
    tui_lines: list[str] = []
    max_w = max(0, cols - 1)

    if start_row < rows:
        hbase = f"TUI T{term_id:04d} I{inc:02d} F{seq:06d} G={cols}x{rows}"
        tui_lines.append(_fit(f"{hbase} H={fnv1a_32(hbase.encode()):08x}", max_w))

    if start_row + 1 < rows - 1:
        pct = (seq * 7 + term_id * 13) % 101
        bar_w = min(max(0, cols - 24), 48)
        fill = (pct * bar_w) // 100
        bar = f"BAR [{'#' * fill}{'.' * (bar_w - fill)}] {pct:3d}% F{seq:06d}"
        tui_lines.append(_fit(bar, max_w))

    payload_len = max(0, cols - 22)
    for r in range(start_row + 2, max(start_row + 2, rows - 1)):
        salt1 = (term_id << 32) | (inc << 16) | r
        p = gen_payload(seed, salt1, seq, payload_len)
        rbody = f"R{r:02d} F{seq % 10000:04d} {p}"
        tui_lines.append(_fit(f"{rbody} H={fnv1a_32(rbody.encode()):08x}", max_w))

    if rows > start_row + 1:
        fh = fnv1a_32("\n".join(tui_lines).encode())
        if done:
            footer = f"END:TUI:{term_id:04d}:{inc:02d}:F{seq:06d}:DONE:H={fh:08x}"
        else:
            footer = f"END:TUI:{term_id:04d}:{inc:02d}:F{seq:06d}:H={fh:08x}"
        tui_lines.append(_fit(footer, max_w))

    return [(start_row + i, line) for i, line in enumerate(tui_lines)]


def expected_resize_rows(
    seed: int, term_id: int, inc: int, seq: int, cols: int, rows: int
) -> list[str]:
    out: list[str] = []
    inner_w = max(0, cols - 2)

    tag_base = f"RSZ T{term_id:04d} I{inc:02d} S{seq:03d} {cols}x{rows}"
    tag = f" {tag_base} H={fnv1a_32(tag_base.encode()):08x} "
    top_inner = tag[:inner_w] if len(tag) >= inner_w else tag + "-" * (inner_w - len(tag))
    out.append(f"+{top_inner}+")

    for r in range(1, max(1, rows - 1)):
        if r == 1 and term_id == 0:
            content = f" ECHO_RSZ T{term_id:04d} S{seq:03d} {cols}x{rows}"
            padded = content[:inner_w] if len(content) >= inner_w else content + " " * (inner_w - len(content))
            out.append(f"|{padded}|")
        else:
            prefix = f"R{r:02d} "
            plen = max(0, inner_w - len(prefix))
            salt1 = (term_id << 24) | (inc << 16) | r
            salt2 = (seq << 16) | (cols << 8) | rows
            p = gen_payload(seed, salt1, salt2, plen)
            body = f"{prefix}{p}"
            padded = body[:inner_w] if len(body) >= inner_w else body + " " * (inner_w - len(body))
            out.append(f"|{padded}|")

    if rows >= 2:
        ftag = f" END:RSZ:{term_id:04d}:{inc:02d}:S{seq:03d}:{cols}x{rows} "
        bot_inner = ftag[:inner_w] if len(ftag) >= inner_w else ftag + "-" * (inner_w - len(ftag))
        out.append(f"+{bot_inner}+")
    return out


@dataclass
class Mismatch:
    term_id: int
    row: int
    reason: str
    expected: str
    actual: str

    def to_dict(self) -> dict[str, object]:
        return {
            "term_id": self.term_id,
            "row": self.row,
            "reason": self.reason,
            "expected": self.expected,
            "actual": self.actual,
        }


def verify_idle_screen(
    screen: VT100Screen,
    seed: int,
    term_id: int,
    inc: int,
    is_echo: bool = False,
) -> list[Mismatch]:
    exp = expected_idle_rows(seed, term_id, inc, screen.cols, screen.rows, is_echo=is_echo)
    mismatches: list[Mismatch] = []
    for r, exp_line in enumerate(exp):
        actual = screen.row_text(r)
        if is_echo and r == 0:
            # Row 0 holds either ECHO_READY or ECHO_ACK for this terminal.
            if not (
                actual.startswith(f"ECHO_READY T{term_id:04d} I{inc:02d}")
                or actual.startswith("ECHO_ACK P") and f" T{term_id:04d} " in actual
            ):
                mismatches.append(Mismatch(term_id, r, "echo_row0_mismatch", exp_line, actual))
            continue
        if actual != exp_line:
            mismatches.append(Mismatch(term_id, r, "row_mismatch", exp_line, actual))
    return mismatches


def verify_log_screen(
    screen: VT100Screen,
    seed: int,
    term_id: int,
    inc: int,
    require_done: bool = True,
) -> tuple[list[Mismatch], int | None]:
    """Verify every visible non-empty log line on screen and monotonic sequence continuity."""
    mismatches: list[Mismatch] = []
    seqs: list[int] = []
    saw_done = False
    done_seq: int | None = None

    for r in range(screen.rows):
        line = screen.row_text(r)
        if not line:
            continue
        md = _LOG_DONE_RE.match(line)
        if md:
            d_tid, d_inc, d_seq = int(md.group(1)), int(md.group(2)), int(md.group(3))
            exp_done = expected_log_done(term_id, inc, d_seq)
            if d_tid != term_id or d_inc != inc or line != exp_done:
                mismatches.append(Mismatch(term_id, r, "log_done_mismatch", exp_done, line))
            else:
                saw_done = True
                done_seq = d_seq
            continue

        ml = _LOG_LINE_RE.match(line)
        if not ml:
            mismatches.append(Mismatch(term_id, r, "log_line_corrupt", f"L T{term_id:04d} I{inc:02d} S...", line))
            continue
        l_tid, l_inc, l_seq = int(ml.group(1)), int(ml.group(2)), int(ml.group(3))
        exp_line = expected_log_line(seed, term_id, inc, l_seq)
        if l_tid != term_id or l_inc != inc or line != exp_line:
            mismatches.append(Mismatch(term_id, r, "log_line_mismatch", exp_line, line))
            continue
        seqs.append(l_seq)

    if not seqs and not saw_done:
        mismatches.append(Mismatch(term_id, 0, "empty_log_screen", "at least one valid log line", ""))
    for i in range(1, len(seqs)):
        if seqs[i] != seqs[i - 1] + 1:
            mismatches.append(
                Mismatch(
                    term_id,
                    i,
                    "log_seq_gap",
                    f"S{seqs[i - 1] + 1:07d}",
                    f"S{seqs[i]:07d}",
                )
            )
    if require_done and not saw_done:
        mismatches.append(
            Mismatch(
                term_id,
                screen.rows - 1,
                "missing_done_sentinel",
                f"DONE:LOG T{term_id:04d} I{inc:02d}",
                screen.row_text(screen.rows - 1),
            )
        )
    if saw_done and seqs and done_seq is not None and seqs[-1] != done_seq:
        mismatches.append(
            Mismatch(
                term_id,
                screen.rows - 1,
                "done_seq_mismatch",
                f"S{done_seq:07d}",
                f"S{seqs[-1]:07d}",
            )
        )
    latest_seq = done_seq if done_seq is not None else (seqs[-1] if seqs else None)
    return mismatches, latest_seq


def verify_tui_screen(
    screen: VT100Screen,
    seed: int,
    term_id: int,
    inc: int,
    echo_reserve_row0: bool = False,
    require_done: bool = True,
) -> tuple[list[Mismatch], int | None]:
    footer = screen.row_text(screen.rows - 1)
    m = _TUI_END_RE.match(footer)
    if not m:
        return (
            [
                Mismatch(
                    term_id,
                    screen.rows - 1,
                    "tui_footer_missing_or_corrupt",
                    f"END:TUI:{term_id:04d}:{inc:02d}:F...",
                    footer,
                )
            ],
            None,
        )
    f_tid, f_inc, seq = int(m.group(1)), int(m.group(2)), int(m.group(3))
    is_done = ":DONE:" in footer
    if require_done and not is_done:
        return (
            [
                Mismatch(
                    term_id,
                    screen.rows - 1,
                    "tui_missing_done_frame",
                    f"END:TUI:{term_id:04d}:{inc:02d}:F...:DONE:H=...",
                    footer,
                )
            ],
            seq,
        )
    if f_tid != term_id or f_inc != inc:
        return (
            [
                Mismatch(
                    term_id,
                    screen.rows - 1,
                    "tui_identity_mismatch",
                    f"END:TUI:{term_id:04d}:{inc:02d}",
                    footer,
                )
            ],
            seq,
        )

    exp = expected_tui_rows(
        seed,
        term_id,
        inc,
        seq,
        screen.cols,
        screen.rows,
        done=is_done,
        echo_reserve_row0=echo_reserve_row0,
    )
    mismatches: list[Mismatch] = []
    for r, exp_line in exp:
        actual = screen.row_text(r)
        if actual != exp_line:
            mismatches.append(Mismatch(term_id, r, "tui_row_mismatch", exp_line, actual))
    if echo_reserve_row0:
        row0 = screen.row_text(0)
        if not (
            row0.startswith(f"ECHO_READY T{term_id:04d}")
            or (row0.startswith("ECHO_ACK P") and f" T{term_id:04d} " in row0)
        ):
            mismatches.append(Mismatch(term_id, 0, "echo_tui_row0_mismatch", "ECHO_READY/ECHO_ACK", row0))
    return mismatches, seq


def verify_resize_screen(
    screen: VT100Screen,
    seed: int,
    term_id: int,
    inc: int,
    expected_cols: int,
    expected_rows: int,
    expected_seq: int | None = None,
) -> list[Mismatch]:
    if screen.cols != expected_cols or screen.rows != expected_rows:
        return [
            Mismatch(
                term_id,
                0,
                "decoder_geometry_mismatch",
                f"{expected_cols}x{expected_rows}",
                f"{screen.cols}x{screen.rows}",
            )
        ]
    bot = screen.row_exact(expected_rows - 1)
    m = _RSZ_END_RE.search(bot)
    if not m:
        return [
            Mismatch(
                term_id,
                expected_rows - 1,
                "resize_footer_missing",
                f"END:RSZ:{term_id:04d}:{inc:02d}:S...:{expected_cols}x{expected_rows}",
                bot,
            )
        ]
    r_tid, r_inc, seq = int(m.group(1)), int(m.group(2)), int(m.group(3))
    r_cols, r_rows = int(m.group(4)), int(m.group(5))
    if (
        r_tid != term_id
        or r_inc != inc
        or r_cols != expected_cols
        or r_rows != expected_rows
        or (expected_seq is not None and seq != expected_seq)
    ):
        return [
            Mismatch(
                term_id,
                expected_rows - 1,
                "resize_metadata_mismatch",
                f"T{term_id:04d} I{inc:02d} S{expected_seq} {expected_cols}x{expected_rows}",
                bot,
            )
        ]

    exp = expected_resize_rows(seed, term_id, inc, seq, expected_cols, expected_rows)
    mismatches: list[Mismatch] = []
    for r, exp_line in enumerate(exp):
        actual = screen.row_exact(r)
        if r == 1 and term_id == 0:
            if not (actual.startswith("| ECHO_RSZ ") or actual.startswith("| ECHO_ACK P")) or not actual.endswith("|"):
                mismatches.append(Mismatch(term_id, r, "resize_echo_row_mismatch", exp_line, actual))
            continue
        if actual != exp_line:
            mismatches.append(Mismatch(term_id, r, "resize_row_mismatch", exp_line, actual))
    return mismatches


def parse_latest_log_seq(screen: VT100Screen) -> int | None:
    """Fast scan from bottom row upward for the latest valid log sequence number."""
    for r in range(screen.rows - 1, -1, -1):
        line = screen.row_text(r)
        if not line:
            continue
        md = _LOG_DONE_RE.match(line)
        if md:
            return int(md.group(3))
        ml = _LOG_LINE_RE.match(line)
        if ml:
            return int(ml.group(3))
    return None


def parse_latest_tui_seq(screen: VT100Screen) -> int | None:
    """Fast check of bottom row for latest TUI frame sequence number."""
    footer = screen.row_text(screen.rows - 1)
    m = _TUI_END_RE.match(footer)
    return int(m.group(3)) if m else None
