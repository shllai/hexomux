"""Pure-Python stdlib HexoMux Wire Protocol v1 (`HMXP`) codec for HM4 qualification.

Decodes `GRID_SNAPSHOT` and `GRID_UPDATE` directly into `VT100Screen.lines` with zero VT100
re-parsing on the client side.
"""

from __future__ import annotations

import re
import struct

# Fast C-engine matcher for consecutive single-cell ASCII entries with reused or default style:
#   0x14 = Normal | AsciiByte | reuse_prev_style (2 bytes: hdr + ascii)
#   0x24 = Normal | AsciiByte | default_style    (2 bytes: hdr + ascii)
_FAST_ASCII_RUN_RE = re.compile(rb"(?:[\x14\x24][\x00-\x7f])+")
_BYTE_LUT = tuple(bytes((i,)) for i in range(256))
_SPACES_LUT = tuple(b" " * i for i in range(256))

MAGIC = b"HMXP"
PROTOCOL_VERSION_V1 = 1
FRAME_HEADER_FMT = "<4sHHHHII"
FRAME_HEADER_LEN = 20
FRAGMENT_HEADER_FMT = "<IHH"
FRAGMENT_HEADER_LEN = 8

FLAG_FRAGMENTED = 0x0001
FLAG_FRAGMENT_FIRST = 0x0002
FLAG_FRAGMENT_LAST = 0x0004

# Opcodes (Protocol v1)
OP_HELLO = 0x0001
OP_WELCOME = 0x0002
OP_PING = 0x0003
OP_PONG = 0x0004
OP_OK = 0x0005
OP_ERROR = 0x0006

OP_TERMINAL_CREATE = 0x0101
OP_TERMINAL_CREATE_RESPONSE = 0x0102
OP_TERMINAL_LIST = 0x0103
OP_TERMINAL_LIST_RESPONSE = 0x0104
OP_TERMINAL_CLOSE = 0x0105
OP_TERMINAL_RESPAWN = 0x0106
OP_TERMINAL_RESPAWN_RESPONSE = 0x0107
OP_TERMINAL_SIGNAL = 0x0108
OP_TERMINAL_WAIT = 0x0109
OP_TERMINAL_WAIT_RESPONSE = 0x010A
OP_TERMINAL_STATE_CHANGED = 0x010B

OP_SUBSCRIBE = 0x0201
OP_SUBSCRIBE_RESPONSE = 0x0202
OP_UNSUBSCRIBE = 0x0203
OP_RESYNC = 0x0204
OP_SET_PRIORITY = 0x0205

OP_GRID_SNAPSHOT = 0x0301
OP_GRID_UPDATE = 0x0302

OP_INPUT_TEXT = 0x0401
OP_INPUT_KEY = 0x0402
OP_INPUT_PASTE = 0x0403
OP_INPUT_RAW = 0x0404
OP_RESIZE = 0x0405

# Capabilities
CAP_FRAGMENTATION = 1 << 0
CAP_KITTY_KEYBOARD = 1 << 8
CAP_SYNCHRONIZED_OUTPUT = 1 << 9
CAP_PRIORITY_SCHEDULING = 1 << 10
CLIENT_CAPS = (
    CAP_FRAGMENTATION
    | CAP_KITTY_KEYBOARD
    | CAP_SYNCHRONIZED_OUTPUT
    | CAP_PRIORITY_SCHEDULING
)

# Subscription priority
PRIO_HIGH = 0
PRIO_NORMAL = 1
PRIO_LOW = 2
PRIO_PAUSED = 3

# Subscribe flags
SUB_FLAG_REQUEST_INITIAL_SNAPSHOT = 0x0001
SUB_FLAG_READ_ONLY = 0x0004

# CellAttrs wire bits
WIRE_HAS_HYPERLINK = 1 << 13
WIRE_HAS_UNDERLINE_COLOR = 1 << 14

_UNPACK_U16 = struct.Struct("<H").unpack_from
_UNPACK_U32 = struct.Struct("<I").unpack_from
_UNPACK_QQQ = struct.Struct("<QQQ").unpack_from
_UNPACK_QQQQ = struct.Struct("<QQQQ").unpack_from
_UNPACK_HHB = struct.Struct("<HHB").unpack_from
_UNPACK_FRAME_HDR = struct.Struct(FRAME_HEADER_FMT).unpack_from
_PACK_FRAME_HDR = struct.Struct(FRAME_HEADER_FMT).pack
_UNPACK_FRAG_HDR = struct.Struct(FRAGMENT_HEADER_FMT).unpack_from


def pack_frame(opcode: int, request_id: int, payload: bytes = b"") -> bytes:
    return _PACK_FRAME_HDR(
        MAGIC,
        PROTOCOL_VERSION_V1,
        opcode,
        0,
        0,
        request_id,
        len(payload),
    ) + payload


def _enc_str_u16(s: str) -> bytes:
    b = s.encode("utf-8")
    return struct.pack("<H", len(b)) + b


def encode_hello(
    request_id: int,
    max_frame_payload_len: int = 262144,
    client_name: str = "hexomux-bench",
) -> bytes:
    payload = (
        struct.pack("<HHQI", 1, 1, CLIENT_CAPS, max_frame_payload_len)
        + _enc_str_u16(client_name)
    )
    return pack_frame(OP_HELLO, request_id, payload)


def _encode_spawn_params(
    argv: list[str],
    cwd: str | None = None,
    env: list[tuple[str, str]] | None = None,
) -> bytes:
    parts = [struct.pack("<H", len(argv))]
    for a in argv:
        parts.append(_enc_str_u16(a))
    if cwd is None:
        parts.append(b"\x00")
    else:
        parts.append(b"\x01" + _enc_str_u16(cwd))
    env_list = env or []
    parts.append(struct.pack("<H", len(env_list)))
    for k, v in env_list:
        parts.append(_enc_str_u16(k))
        parts.append(_enc_str_u16(v))
    return b"".join(parts)


def encode_terminal_create(
    request_id: int,
    cols: int,
    rows: int,
    argv: list[str],
    cwd: str | None = None,
    env: list[tuple[str, str]] | None = None,
) -> bytes:
    payload = struct.pack("<HH", cols, rows) + _encode_spawn_params(argv, cwd, env)
    return pack_frame(OP_TERMINAL_CREATE, request_id, payload)


def encode_terminal_respawn(
    request_id: int,
    terminal_id: int,
    incarnation: int,
    argv: list[str],
    cwd: str | None = None,
    env: list[tuple[str, str]] | None = None,
) -> bytes:
    payload = struct.pack("<QQ", terminal_id, incarnation) + _encode_spawn_params(argv, cwd, env)
    return pack_frame(OP_TERMINAL_RESPAWN, request_id, payload)


def encode_terminal_close(
    request_id: int,
    terminal_id: int,
    incarnation: int,
    force: bool = True,
) -> bytes:
    payload = struct.pack("<QQB", terminal_id, incarnation, 1 if force else 0)
    return pack_frame(OP_TERMINAL_CLOSE, request_id, payload)


def encode_terminal_signal(
    request_id: int,
    terminal_id: int,
    incarnation: int,
    signal_tag: int = 3,  # 3 = SIGKILL
) -> bytes:
    payload = struct.pack("<QQB", terminal_id, incarnation, signal_tag)
    return pack_frame(OP_TERMINAL_SIGNAL, request_id, payload)


def encode_subscribe(
    request_id: int,
    terminal_id: int,
    incarnation: int | None,
    priority: int,
    max_fps: int,
    flags: int = SUB_FLAG_REQUEST_INITIAL_SNAPSHOT,
) -> bytes:
    if incarnation is None:
        inc_bytes = b"\x00"
    else:
        inc_bytes = struct.pack("<BQ", 1, incarnation)
    payload = (
        struct.pack("<Q", terminal_id)
        + inc_bytes
        + struct.pack("<BHH", priority, max_fps, flags)
    )
    return pack_frame(OP_SUBSCRIBE, request_id, payload)


def encode_set_priority(
    request_id: int,
    terminal_id: int,
    priority: int,
    max_fps: int,
) -> bytes:
    payload = struct.pack("<QBH", terminal_id, priority, max_fps)
    return pack_frame(OP_SET_PRIORITY, request_id, payload)


def encode_resync(
    request_id: int,
    terminal_id: int,
    incarnation: int,
    last_seen_seq: int,
) -> bytes:
    payload = struct.pack("<QQQ", terminal_id, incarnation, last_seen_seq)
    return pack_frame(OP_RESYNC, request_id, payload)


def encode_input_raw(
    request_id: int,
    terminal_id: int,
    incarnation: int,
    data: bytes,
) -> bytes:
    payload = struct.pack("<QQI", terminal_id, incarnation, len(data)) + data
    return pack_frame(OP_INPUT_RAW, request_id, payload)


def encode_resize(
    request_id: int,
    terminal_id: int,
    incarnation: int,
    cols: int,
    rows: int,
    cell_width_px: int = 0,
    cell_height_px: int = 0,
) -> bytes:
    payload = struct.pack(
        "<QQHHHH",
        terminal_id,
        incarnation,
        cols,
        rows,
        cell_width_px,
        cell_height_px,
    )
    return pack_frame(OP_RESIZE, request_id, payload)


def decode_terminal_info_ref(payload: bytes) -> tuple[int, int, int, int]:
    """Extract `(terminal_id, incarnation, cols, rows)` from `TerminalCreateResponse` / `TerminalRespawnResponse`."""
    tid, inc, cols, rows = struct.unpack_from("<QQHH", payload, 0)
    return tid, inc, cols, rows


def decode_error(payload: bytes) -> tuple[int, str]:
    code = _UNPACK_U16(payload, 0)[0]
    off = 2
    has_ref = payload[off]
    off += 1
    if has_ref:
        off += 16
    mlen = _UNPACK_U16(payload, off)[0]
    off += 2
    msg = payload[off : off + mlen].decode("utf-8", errors="replace")
    return code, msg


def _skip_color(buf: bytes, off: int) -> int:
    tag = buf[off]
    if tag == 0:
        return off + 1
    if tag == 1:
        return off + 2
    if tag == 2:
        return off + 4
    raise ValueError(f"invalid Color tag {tag}")


def _decode_grid_row_into(
    buf: bytes,
    off: int,
    cols: int,
    dest: bytearray,
) -> int:
    """Decode one wire `GridRow` directly into `dest` (len == cols), returning new byte offset."""
    # row_flags: u8, entry_count: u16
    off += 1
    entry_count = buf[off] | (buf[off + 1] << 8)
    off += 2

    col = 0
    idx = 0
    fast_match = _FAST_ASCII_RUN_RE.match
    byte_lut = _BYTE_LUT
    spaces_lut = _SPACES_LUT
    buf_len = len(buf)
    while idx < entry_count:
        hdr = buf[off]
        if hdr == 0x14 or hdr == 0x24:
            max_end = off + ((entry_count - idx) << 1)
            if max_end > buf_len:
                max_end = buf_len
            m = fast_match(buf, off, max_end)
            if m is not None:
                end = m.end()
                count = (end - off) >> 1
                dest[col : col + count] = buf[off + 1 : end : 2]
                col += count
                idx += count
                off = end
                continue
        elif hdr == 0x54 or hdr == 0x64:
            # Repeat single ASCII byte with reused or default style
            rep = buf[off + 1] | (buf[off + 2] << 8)
            dest[col : col + rep] = byte_lut[buf[off + 3]] * rep
            col += rep
            idx += 1
            off += 4
            continue
        elif hdr == 0x50 or hdr == 0x60:
            # Repeat empty (space) cells with reused or default style
            rep = buf[off + 1] | (buf[off + 2] << 8)
            dest[col : col + rep] = spaces_lut[rep] if rep < 256 else b" " * rep
            col += rep
            idx += 1
            off += 3
            continue
        elif hdr == 0x10 or hdr == 0x20:
            # Single empty (space) cell with reused or default style
            dest[col] = 0x20
            col += 1
            idx += 1
            off += 1
            continue

        off += 1
        idx += 1
        content_kind = (hdr >> 2) & 0x03
        if hdr & 0x40:  # has_repeat
            repeat = buf[off] | (buf[off + 1] << 8)
            off += 2
        else:
            repeat = 1

        if not (hdr & 0x30):  # inline CellStyle
            off = _skip_color(buf, off)
            off = _skip_color(buf, off)
            wire_attrs = buf[off] | (buf[off + 1] << 8)
            off += 2
            if wire_attrs & WIRE_HAS_UNDERLINE_COLOR:
                off = _skip_color(buf, off)
            if wire_attrs & WIRE_HAS_HYPERLINK:
                off += 4

        if content_kind == 0:  # Empty -> space
            end_col = col + repeat
            if repeat == 1:
                dest[col] = 0x20
            else:
                dest[col:end_col] = spaces_lut[repeat] if repeat < 256 else b" " * repeat
            col = end_col
        elif content_kind == 1:  # AsciiByte
            ch_byte = buf[off]
            off += 1
            end_col = col + repeat
            if repeat == 1:
                dest[col] = ch_byte
            else:
                dest[col:end_col] = byte_lut[ch_byte] * repeat
            col = end_col
        elif content_kind == 2:  # UnicodeScalar (u32)
            cp = _UNPACK_U32(buf, off)[0]
            off += 4
            ch_byte = cp if cp < 0x80 else 0x3F  # '?'
            end_col = col + repeat
            dest[col:end_col] = byte_lut[ch_byte] * repeat
            col = end_col
        else:  # Grapheme (u8 len + utf8)
            glen = buf[off]
            off += 1 + glen
            end_col = col + repeat
            dest[col:end_col] = b"?" * repeat
            col = end_col

    return off


def decode_grid_snapshot_into(
    payload: bytes,
    screen_lines_fn: object,
) -> tuple[int, int, int, int, int]:
    """Decode `GRID_SNAPSHOT` into screen lines returned by `screen_lines_fn(tid, inc, cols, rows)`.

    Returns `(terminal_id, incarnation, frame_seq, cols, rows)`.
    """
    tid, inc, frame_seq = _UNPACK_QQQ(payload, 0)
    cols, rows, _screen_kind = _UNPACK_HHB(payload, 24)
    # cursor (7 bytes: u16 col, u16 row, u8 visible, u8 shape, u8 blinking) + modes (u32) = 11 bytes
    off = 29 + 7 + 4
    title_len = _UNPACK_U16(payload, off)[0]
    off += 2 + title_len
    # scrollback_lines: u32
    off += 4

    lines: list[bytearray] | None = screen_lines_fn(tid, inc, cols, rows)  # type: ignore[operator]
    if lines is None:
        return tid, inc, frame_seq, cols, rows

    for r in range(rows):
        off = _decode_grid_row_into(payload, off, cols, lines[r])
    return tid, inc, frame_seq, cols, rows


def decode_grid_update_into(
    payload: bytes,
    screen_lines_fn: object,
) -> tuple[int, int, int, int, int, int]:
    """Decode `GRID_UPDATE` into screen lines returned by `screen_lines_fn(tid, inc, cols, rows, base_seq)`.

    Returns `(terminal_id, incarnation, base_seq, frame_seq, cols, rows)`.
    """
    tid, inc, base_seq, frame_seq = _UNPACK_QQQQ(payload, 0)
    cols, rows, _screen_kind = _UNPACK_HHB(payload, 32)
    # cursor (7 bytes) + modes (4 bytes)
    off = 37 + 7 + 4
    has_title = payload[off]
    off += 1
    if has_title:
        title_len = _UNPACK_U16(payload, off)[0]
        off += 2 + title_len
    # scrollback_lines: u32
    off += 4
    dirty_count = _UNPACK_U16(payload, off)[0]
    off += 2

    lines: list[bytearray] | None = screen_lines_fn(tid, inc, cols, rows, base_seq)  # type: ignore[operator]
    if lines is None or dirty_count == 0:
        return tid, inc, base_seq, frame_seq, cols, rows

    for _ in range(dirty_count):
        row_idx = payload[off] | (payload[off + 1] << 8)
        off += 2
        off = _decode_grid_row_into(payload, off, cols, lines[row_idx])
    return tid, inc, base_seq, frame_seq, cols, rows


class FrameStreamDecoder:
    """Incremental HMXP wire frame parser + fragment reassembler."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._inflight: dict[int, tuple[int, int, int, int, bytearray]] = {}

    def feed(self, chunk: bytes) -> list[tuple[int, int, bytes]]:
        """Append bytes and return list of complete `(opcode, request_id, payload)` messages."""
        if chunk:
            self._buf.extend(chunk)

        out: list[tuple[int, int, bytes]] = []
        buf = self._buf
        n = len(buf)
        off = 0

        while n - off >= FRAME_HEADER_LEN:
            magic, ver, opcode, flags, _res, req_id, plen = _UNPACK_FRAME_HDR(buf, off)
            if magic != MAGIC or ver != PROTOCOL_VERSION_V1:
                raise ValueError(f"invalid HMXP frame header: magic={magic!r} ver={ver}")
            if n - off < FRAME_HEADER_LEN + plen:
                break
            payload_start = off + FRAME_HEADER_LEN
            payload_end = payload_start + plen
            off = payload_end

            if flags & FLAG_FRAGMENTED:
                stream_id, frag_idx, frag_count = _UNPACK_FRAG_HDR(buf, payload_start)
                chunk_bytes = buf[payload_start + FRAGMENT_HEADER_LEN : payload_end]
                if frag_idx == 0:
                    acc = bytearray(chunk_bytes)
                    if frag_count == 1:
                        out.append((opcode, req_id, bytes(acc)))
                    else:
                        self._inflight[stream_id] = (opcode, req_id, frag_count, 1, acc)
                else:
                    entry = self._inflight.get(stream_id)
                    if entry is None:
                        raise ValueError(f"unexpected fragment stream_id={stream_id}")
                    e_op, e_req, e_cnt, expected_idx, acc = entry
                    if frag_idx != expected_idx:
                        raise ValueError(
                            f"out-of-order fragment: got {frag_idx}, expected {expected_idx}"
                        )
                    acc.extend(chunk_bytes)
                    if frag_idx + 1 == e_cnt:
                        del self._inflight[stream_id]
                        out.append((e_op, e_req, bytes(acc)))
                    else:
                        self._inflight[stream_id] = (e_op, e_req, e_cnt, expected_idx + 1, acc)
            else:
                out.append((opcode, req_id, bytes(buf[payload_start:payload_end])))

        if off > 0:
            del buf[:off]
        return out
