# HexoMux Wire Protocol v1 (`HMXP`)

Status: **Frozen v1 Contract**  
Reference Implementation: `crates/hexomux-proto`  
Golden Fixtures & Mock Server: `fixtures/v1/` and `crates/hexomux-mock`

---

## 1. Design Principles & Identity Model

HexoMux Wire Protocol v1 is a versioned, length-prefixed binary protocol for streaming live terminal grids and delivering low-latency interactive input between a standalone HexoMux server and one or more clients (headless clients, standalone visual viewer, or future HexoKit clients).

Key invariants:

1. **Opaque Identity Only:** Every terminal is addressed solely by an opaque `terminal_id: u64` paired with a monotonically increasing `incarnation: u64` (`TerminalRef`).
   - Clients **MUST NOT** infer ordering, grouping, layout, or reuse semantics from `terminal_id`.
   - Respawning a terminal keeps its `terminal_id` and increments `incarnation`, preventing stale frames, input, or signals from colliding with a new process.
   - **Zero UI/tmux leakage:** There are no sessions, windows, panes, tabs, splits, or layout trees anywhere in Protocol v1.
2. **Bounded Frames & Head-of-Line Protection:** Every wire frame has a strict negotiated payload ceiling (`max_frame_payload_len`, default 256 KiB, hard ceiling 1 MiB). Oversized messages (such as large `GRID_SNAPSHOT` frames) are fragmented so interactive `INPUT_*`, `PING`, and high-priority `GRID_UPDATE` frames can interleave without blocking.
3. **Explicit Versioning & Capability Gating:** Every frame carries an explicit protocol version, and every session starts with `HELLO` / `WELCOME` version and capability negotiation. Unknown versions are rejected explicitly; unnegotiated capability-gated opcodes are rejected with `ErrorCode::CapabilityNotNegotiated`.
4. **Native Grid Semantics:** Cells model default/256-indexed/24-bit RGB colors, SGR attributes, colored underlines, OSC 8 hyperlink IDs, wide CJK (`Wide` + `SpacerTail` + end-of-row `SpacerHead`), multi-codepoint UTF-8 grapheme clusters, soft-wrapped rows, normal/alternate screen buffers, cursor shapes, and terminal mode bitmasks (aligned with `libghostty-vt`).

---

## 2. Transport & Same-User Security

- **Transport:** Local Unix domain stream socket (`AF_UNIX`, `SOCK_STREAM`).
- **Filesystem Permissions:**
  - Socket parent directories created by the server MUST use mode `0700`.
  - The bound Unix domain socket file MUST use mode `0600` (same-user read/write only).
  - Servers replacing a stale socket path MUST verify the existing path is a Unix socket before unlinking.
- **Peer Credentials (Defense in Depth):** Implementations on Linux (`SO_PEERCRED`) and macOS (`LOCAL_PEERCRED` / `getpeereid`) MAY additionally verify that the connecting peer's effective UID matches the server's UID and close the connection on mismatch.

---

## 3. Binary Encoding Conventions

- **Byte Order:** All multi-byte integers (`u16`, `u32`, `i32`, `u64`) are **little-endian**.
- **Booleans:** 1 byte (`0 = false`, `1 = true`; any other byte value MUST be rejected).
- **Strings:** UTF-8 validated, length-prefixed (`u16` length + bytes, or `u32` length + bytes for larger text inputs), subject to explicit per-field byte limits.
- **Optionals:** `bool` presence flag (`0` = absent, `1` = present followed by value).
- **Strict Decoding:** Receivers MUST reject unknown enum tags, non-zero reserved bits/fields, out-of-bounds lengths, malformed UTF-8, and any trailing unread bytes inside a message payload.

---

## 4. Wire Framing & Bounds

Every wire packet consists of a fixed **20-byte header** followed by `payload_len` bytes:

```text
Offset  Size  Type      Field
------  ----  --------  ------------------------------------------------
0       4     [u8; 4]   magic        = "HMXP" (0x48, 0x4D, 0x58, 0x50)
4       2     u16       version      = 1 (PROTOCOL_VERSION_V1)
6       2     u16       opcode       = Message opcode
8       2     u16       flags        = FrameFlags bitmask
10      2     u16       reserved     = 0 (MUST be 0 in v1)
12      4     u32       request_id   = Correlation ID (0 for push frames)
16      4     u32       payload_len  = Payload byte length
20      N     [u8; N]   payload      = Encoded message or fragment bytes
```

### Frame Flags (`u16`)

| Bit | Constant | Meaning |
| --- | --- | --- |
| `0x0001` | `FLAG_FRAGMENTED` | Payload starts with an 8-byte `FragmentHeader`. |
| `0x0002` | `FLAG_FRAGMENT_FIRST` | First fragment (`fragment_index == 0`). Requires `FLAG_FRAGMENTED`. |
| `0x0004` | `FLAG_FRAGMENT_LAST` | Final fragment (`fragment_index + 1 == fragment_count`). Requires `FLAG_FRAGMENTED`. |
| `0xFFF8` | Reserved | MUST be `0`. Receivers reject unknown flag bits. |

### Protocol Limits

| Constant | Value | Description |
| --- | --- | --- |
| `FRAME_HEADER_LEN` | `20` bytes | Fixed wire frame header length |
| `FRAGMENT_HEADER_LEN` | `8` bytes | Fixed fragment prefix length |
| `MIN_FRAME_PAYLOAD_LEN` | `16 KiB` (`16384`) | Minimum negotiable frame payload ceiling |
| `DEFAULT_MAX_FRAME_PAYLOAD_LEN` | `256 KiB` (`262144`) | Default frame payload ceiling |
| `MAX_FRAME_PAYLOAD_LEN` | `1 MiB` (`1048576`) | Hard upper bound on a single wire frame |
| `MAX_REASSEMBLED_MESSAGE_LEN` | `8 MiB` (`8388608`) | Hard upper bound on a reassembled message |
| `MAX_FRAGMENT_COUNT` | `64` | Maximum fragments per logical message |
| `MAX_INFLIGHT_FRAGMENT_STREAMS` | `64` | Maximum concurrent fragmented streams per connection |
| `MAX_GRID_COLS` / `MAX_GRID_ROWS` | `1024` / `512` | Valid grid dimensions (`1..=max`) |
| `MAX_GRAPHEME_BYTES` | `64` bytes | Maximum UTF-8 bytes per cell grapheme cluster |
| `MAX_TEXT_INPUT_LEN` | `64 KiB` | Maximum bytes in `INPUT_TEXT` / `INPUT_RAW` |
| `MAX_PASTE_LEN` | `256 KiB` | Maximum bytes in `INPUT_PASTE` / `ClipboardSet` |
| `MAX_SCROLLBACK_PAGE_ROWS` | `512` | Maximum rows per `SCROLLBACK_GET` / `SCROLLBACK_PAGE` |

---

## 5. Fragmentation & Interleaving

When an encoded message payload exceeds the negotiated `max_frame_payload_len`, the sender splits it into chunks of size `max_frame_payload_len - 8` and prepends an 8-byte `FragmentHeader` to each frame's payload:

```text
Offset  Size  Type  Field
------  ----  ----  -------------------------------------------
0       4     u32   stream_id       Unique per in-flight stream
4       2     u16   fragment_index  0-based strictly monotonic
6       2     u16   fragment_count  Total fragments (1..=64)
8       K     [u8]  chunk           Slice of logical payload
```

Rules:
- Unfragmented frames and distinct `stream_id` fragmented streams **MAY** be interleaved freely on the socket (e.g. interleaving a high-priority `GRID_UPDATE` or `PONG` between fragments of a large background `GRID_SNAPSHOT`).
- Within a `stream_id`, fragments MUST arrive in exact order `0, 1, ..., fragment_count - 1` with matching `opcode`, `request_id`, and `fragment_count`, and with `FLAG_FRAGMENT_FIRST` set iff `fragment_index == 0` and `FLAG_FRAGMENT_LAST` set iff `fragment_index + 1 == fragment_count`.
- Violating any fragmentation invariant or exceeding `MAX_REASSEMBLED_MESSAGE_LEN` / `MAX_INFLIGHT_FRAGMENT_STREAMS` terminates reassembly with a protocol error.

---

## 6. Handshake, Version Negotiation & Capabilities

1. Immediately after connecting, the client MUST send an unfragmented `HELLO` (`0x0001`) frame.
2. **Unknown-Version Rejection:**
   - If the incoming frame header has `version != 1`, the server replies with `ERROR` (`code = UnsupportedVersion`, encoded using a v1 frame header) and closes the socket.
   - If `HELLO`'s `[client_min_version, client_max_version]` range is invalid (`min > max`) or does not contain `1`, the server replies with `ERROR` (`code = UnsupportedVersion`) and closes the socket.
3. Otherwise, the server computes:
   - `negotiated_version = 1`
   - `negotiated_capabilities = client_capabilities & server_capabilities`
   - `max_frame_payload_len = clamp(min(client_max, server_max), 16 KiB, 1 MiB)`
4. The server responds with `WELCOME` (`0x0002`) carrying `request_id` equal to `HELLO`'s `request_id`.
5. **Capability Gating:** Sending any capability-gated opcode or event whose required bit is not present in `negotiated_capabilities` MUST be rejected with `ERROR { code: CapabilityNotNegotiated }`.

### Capability Bitmask (`u64`)

| Bit | Constant | Scope |
| --- | --- | --- |
| `1 << 0` | `CAP_FRAGMENTATION` | Multi-frame fragmentation & reassembly |
| `1 << 1` | `CAP_SCROLLBACK` | `SCROLLBACK_GET` (`0x0501`) / `SCROLLBACK_PAGE` (`0x0502`) |
| `1 << 2` | `CAP_EVENTS_MOUSE` | `MouseModeChanged` event & `INPUT_MOUSE` (`0x0602`) |
| `1 << 3` | `CAP_EVENTS_FOCUS` | `FocusChanged` event & `INPUT_FOCUS` (`0x0603`) |
| `1 << 4` | `CAP_EVENTS_HYPERLINKS` | `HyperlinkDefine` event & cell `hyperlink_id` |
| `1 << 5` | `CAP_EVENTS_CLIPBOARD` | `ClipboardSet` (OSC 52) event |
| `1 << 6` | `CAP_EVENTS_BELL` | `Bell` (BEL) event |
| `1 << 7` | `CAP_EVENTS_PROGRESS` | `Progress` (OSC 9;4) event |
| `1 << 8` | `CAP_KITTY_KEYBOARD` | Extended keyboard protocol mode hints |
| `1 << 9` | `CAP_SYNCHRONIZED_OUTPUT` | DEC mode 2026 synchronized output hints |
| `1 << 10` | `CAP_PRIORITY_SCHEDULING` | Per-subscription priority & FPS pacing (`SET_PRIORITY`) |
| `1 << 11` | `CAP_RESTORABLE_STATE` | Distinct `TerminalState::Restorable` (`tag = 2`) for manifest-reloaded terminals |
| `1 << 12` | `CAP_TERMINAL_METADATA` | Live metadata (`TERMINAL_DESCRIBE`, `TERMINAL_SET_LABELS`) |
| `1 << 13` | `CAP_OWNERSHIP_TAKEOVER` | Explicit interactive takeover (`SubscribeFlags::TAKE_OWNERSHIP`) & `OwnershipChanged` event |
| `1 << 14` | `CAP_LIFECYCLE_EVENTS` | Global daemon lifecycle push stream (`SUBSCRIBE_LIFECYCLE`, `UNSUBSCRIBE_LIFECYCLE`, `LIFECYCLE_EVENT`) |
| `1 << 15..63` | Reserved | Masked out by intersection if unrecognized |

---

## 7. Message Groups & Opcodes

### Common Compound Types

- **`TerminalRef` (16 bytes):** `terminal_id: u64`, `incarnation: u64`
- **`TerminalState`:** `0` (`Running`) | `1` (`Exited { exit_code: Option<i32>, signal: Option<u32> }`) | `2` (`Restorable` — manifest-reloaded terminal awaiting explicit `TERMINAL_RESPAWN`; gated by `CAP_RESTORABLE_STATE`, downgraded to `Exited { exit_code: None, signal: None }` for clients that do not negotiate `CAP_RESTORABLE_STATE`)
- **`TerminalInfo`:** `terminal_ref: TerminalRef`, `cols: u16`, `rows: u16`, `state: TerminalState`, `title: str_u16`, `created_at_ms: u64`

**PTY Self-Identity Environment Injection:** Servers authoritatively inject `HEXOMUX_TERMINAL_ID`, `HEXOMUX_INCARNATION`, and `HEXOMUX_SOCKET` into every spawned and respawned PTY process so in-terminal tools self-locate unambiguously across per-workspace `hexomuxd` instances. Caller-supplied values for these keys are ignored, and they are never persisted in `manifest.json`. Ephemeral/secret environment variables (marked via `HEXOMUX_EPHEMERAL_ENV=K1,K2` or `*`, matching well-known secret key suffixes, or matching daemon `--manifest-exclude-env` patterns) are delivered to the child PTY but excluded from persisted manifest descriptors.

### 7.1 Session & Control (`0x0001..=0x0006`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0001` | `HELLO` | C→S | `client_min_version: u16`, `client_max_version: u16`, `capabilities: u64`, `max_frame_payload_len: u32`, `client_name: str_u16(<=128)` |
| `0x0002` | `WELCOME` | S→C | `negotiated_version: u16`, `server_capabilities: u64`, `negotiated_capabilities: u64`, `max_frame_payload_len: u32`, `max_paste_len: u32`, `server_name: str_u16(<=128)`, `server_instance_id: u64` |
| `0x0003` | `PING` | Both | `nonce: u64`, `timestamp_us: u64` |
| `0x0004` | `PONG` | Both | `nonce: u64`, `timestamp_us: u64` |
| `0x0005` | `OK` | S→C | *(empty)* |
| `0x0006` | `ERROR` | S→C | `code: u16`, `terminal_ref: Option<TerminalRef>`, `message: str_u16(<=1024)` |

### 7.2 Terminal Lifecycle (`0x0101..=0x010B`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0101` | `TERMINAL_CREATE` | C→S | `cols: u16`, `rows: u16`, `argv: [str_u16]`, `cwd: Option<str_u16>`, `env: [(str_u16, str_u16)]` |
| `0x0102` | `TERMINAL_CREATE_RESPONSE` | S→C | `info: TerminalInfo` |
| `0x0103` | `TERMINAL_LIST` | C→S | *(empty)* |
| `0x0104` | `TERMINAL_LIST_RESPONSE` | S→C | `count: u32`, `terminals: [TerminalInfo; count]` |
| `0x0105` | `TERMINAL_CLOSE` | C→S | `terminal_ref: TerminalRef`, `force: bool` |
| `0x0106` | `TERMINAL_RESPAWN` | C→S | `terminal_ref: TerminalRef`, `argv`, `cwd`, `env` |
| `0x0107` | `TERMINAL_RESPAWN_RESPONSE` | S→C | `info: TerminalInfo` *(with `incarnation + 1`)* |
| `0x0108` | `TERMINAL_SIGNAL` | C→S | `terminal_ref: TerminalRef`, `signal: SignalKind` (`1=SIGINT..9=SIGUSR2, 255+u32=Raw`) |
| `0x0109` | `TERMINAL_WAIT` | C→S | `terminal_ref: TerminalRef`, `timeout_ms: u32` (`0`=poll, `u32::MAX`=indefinite) |
| `0x010A` | `TERMINAL_WAIT_RESPONSE` | S→C | `terminal_ref: TerminalRef`, `status: WaitStatus` (`0=Running`, `1=Exited`, `2=TimedOut`) |
| `0x010B` | `TERMINAL_STATE_CHANGED` | S→C | `terminal_ref: TerminalRef`, `state: TerminalState` *(push, `request_id = 0`)* |

### 7.3 Subscriptions & Priority (`0x0201..=0x0205`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0201` | `SUBSCRIBE` | C→S | `terminal_id: u64`, `incarnation: Option<u64>`, `priority: u8` (`0=High, 1=Normal, 2=Low, 3=Paused`), `max_fps: u16` (`0`=default), `flags: u16` (`0x1=REQUEST_INITIAL_SNAPSHOT`, `0x2=INCLUDE_EVENTS`, `0x4=READ_ONLY`, `0x8=TAKE_OWNERSHIP`) |
| `0x0202` | `SUBSCRIBE_RESPONSE` | S→C | `terminal_ref: TerminalRef`, `priority: u8`, `effective_max_fps: u16` |
| `0x0203` | `UNSUBSCRIBE` | C→S | `terminal_id: u64` |
| `0x0204` | `RESYNC` | C→S | `terminal_ref: TerminalRef`, `last_seen_seq: u64` *(server replies `OK` + atomic `GRID_SNAPSHOT`)* |
| `0x0205` | `SET_PRIORITY` | C→S | `terminal_id: u64`, `priority: u8`, `max_fps: u16` |

### 7.4 Grid Frames (`0x0301..=0x0302`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0301` | `GRID_SNAPSHOT` | S→C | `terminal_ref`, `frame_seq: u64 (>=1)`, `cols: u16`, `rows: u16`, `screen: u8` (`0=Normal, 1=Alternate`), `cursor: CursorState`, `modes: u32`, `title: str_u16`, `scrollback_lines: u32`, `rows_data: [GridRow; rows]` |
| `0x0302` | `GRID_UPDATE` | S→C | `terminal_ref`, `base_seq: u64`, `frame_seq: u64 (>base_seq)`, `cols: u16`, `rows: u16`, `screen: u8`, `cursor: CursorState`, `modes: u32`, `title: Option<str_u16>`, `scrollback_lines: u32`, `dirty_count: u16`, `dirty_rows: [(row_index: u16, row: GridRow); dirty_count]` |

**Sequencing & Resync Rules:**
- `frame_seq` starts at `1` per `(terminal_id, incarnation)` and strictly increases.
- Grid resizes, screen buffer switches (`Normal <-> Alternate`), and respawns **MUST** emit a full atomic `GRID_SNAPSHOT`.
- A `GRID_UPDATE` carries `base_seq` equal to the subscriber's last delivered `frame_seq` (supporting server-side frame coalescing where `frame_seq > base_seq + 1` without gaps). If a client receives a `GRID_UPDATE` whose `base_seq` does not match its local `frame_seq`, it **MUST** send `RESYNC`.

#### `CursorState` (7 bytes)
`col: u16`, `row: u16`, `visible: bool`, `shape: u8` (`0=Block, 1=Underline, 2=Bar, 3=HollowBlock`), `blinking: bool`.

#### `TerminalModes` (`u32` bitmask)
`AUTO_WRAP (1<<0)`, `ORIGIN_MODE (1<<1)`, `APPLICATION_CURSOR_KEYS (1<<2)`, `APPLICATION_KEYPAD (1<<3)`, `BRACKETED_PASTE (1<<4)`, `FOCUS_REPORTING (1<<5)`, `MOUSE_X10 (1<<6)`, `MOUSE_BUTTON_EVENT (1<<7)`, `MOUSE_ANY_EVENT (1<<8)`, `MOUSE_SGR_EXT (1<<9)`, `ALT_SCREEN (1<<10)`, `SYNCHRONIZED_OUTPUT (1<<11)`, `REVERSE_VIDEO (1<<12)`, `INSERT_MODE (1<<13)`, `LINEFEED_NEWLINE (1<<14)`, `KITTY_KEYBOARD_ACTIVE (1<<15)`.

#### `GridRow` Wire Encoding (Deterministic RLE + Style Reuse)
- `row_flags: u8` (`0x01=WRAPPED`, `0x02=DOUBLE_WIDTH`, `0x04=DOUBLE_HEIGHT_TOP`, `0x08=DOUBLE_HEIGHT_BOTTOM`)
- `entry_count: u16`
- Repeated `entry_count` times:
  - `cell_header: u8`:
    - bits `0..2`: `CellWidth` (`0=Normal`, `1=Wide`, `2=SpacerTail`, `3=SpacerHead`)
    - bits `2..4`: `content_kind` (`0=Empty`, `1=AsciiByte(u8 < 0x80)`, `2=UnicodeScalar(u32)`, `3=Grapheme(u8 len + UTF-8 bytes)`)
    - bit `4`: `reuse_prev_style` (reuses previous entry's `CellStyle` in this row; invalid on entry 0)
    - bit `5`: `default_style` (uses `CellStyle::default()` with 0 bytes; mutually exclusive with bit 4)
    - bit `6`: `has_repeat` (if set, `repeat: u16 >= 1` immediately follows `cell_header`; otherwise `repeat = 1`)
    - bit `7`: reserved (`0`)
  - Optional `repeat: u16`
  - Optional inline `CellStyle` (when `!reuse_prev_style && !default_style`):
    - `fg: Color` (`0=Default`, `1+u8=Indexed`, `2+3*u8=Rgb`)
    - `bg: Color`
    - `wire_attrs: u16` (bits `0..12` SGR attrs: `BOLD`, `FAINT`, `ITALIC`, `UNDERLINE_SINGLE`, `UNDERLINE_DOUBLE`, `UNDERLINE_CURLY`, `UNDERLINE_DOTTED`, `UNDERLINE_DASHED`, `BLINK`, `INVERSE`, `INVISIBLE`, `STRIKETHROUGH`, `OVERLINE`; bit `13` = `hyperlink_id: u32` follows; bit `14` = `underline_color: Color` follows; bit `15` = reserved `0`)
    - Optional `underline_color: Color`
    - Optional `hyperlink_id: u32`
  - Content bytes according to `content_kind`.
- The sum of `repeat` across all entries in a row MUST equal `cols`.

### 7.5 Interactive Input & Resize (`0x0401..=0x0405`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0401` | `INPUT_TEXT` | C→S | `terminal_ref: TerminalRef`, `text: str_u32(<=64 KiB)` |
| `0x0402` | `INPUT_KEY` | C→S | `terminal_ref: TerminalRef`, `key: KeyCode`, `modifiers: u8` (`SHIFT..NUM_LOCK`), `event_kind: u8` (`0=Press, 1=Repeat, 2=Release`) |
| `0x0403` | `INPUT_PASTE` | C→S | `terminal_ref: TerminalRef`, `data: bytes_u32(<=max_paste_len <= 256 KiB)` |
| `0x0404` | `INPUT_RAW` | C→S | `terminal_ref: TerminalRef`, `bytes: bytes_u32(<=64 KiB)` |
| `0x0405` | `RESIZE` | C→S | `terminal_ref: TerminalRef`, `cols: u16`, `rows: u16`, `cell_width_px: u16`, `cell_height_px: u16` |

**Interactive Ownership & Safe Resize Rules:**
- Each terminal allows at most **one active interactive owner** and unlimited **read-only observers**.
- Subscribing with `priority = High` and without `READ_ONLY` (`0x0004`) acquires interactive ownership if the terminal currently has no owner; otherwise the subscriber is admitted as a read-only observer (reflected by a downgraded `priority` in `SUBSCRIBE_RESPONSE`).
- Subscribing with `TAKE_OWNERSHIP` (`0x0008`, requires `CAP_OWNERSHIP_TAKEOVER`, `priority = High`, and `!READ_ONLY`) explicitly transfers interactive ownership from any currently attached owner to the caller, demoting the previous owner to a read-only observer (`priority = Normal`) and emitting `TerminalEvent::OwnershipChanged` to subscribed `INCLUDE_EVENTS` viewers. Combining `TAKE_OWNERSHIP` with `READ_ONLY` or `priority != High` fails with `ErrorCode::InvalidArgument`; using it without `CAP_OWNERSHIP_TAKEOVER` fails with `ErrorCode::CapabilityNotNegotiated`.
- Subscribing with `READ_ONLY` (`0x0004`) or `priority != High` always subscribes as a read-only observer and never acquires interactive ownership.
- Servers recheck `terminal_id`, `incarnation`, running state, and ownership at dispatch time. `INPUT_*` and `RESIZE` from read-only observers or non-owners (when an interactive owner is active) are rejected with `ErrorCode::ReadOnly`. `RESIZE` is accepted **only** from the active interactive owner and propagates an atomic `GRID_SNAPSHOT` to all viewers. Unsubscribed programmatic `INPUT_*` is permitted only against detached terminals (no active interactive owner). No buffered input is ever replayed on reconnect.

### 7.6 Capability-Gated Scrollback History (`0x0501..=0x0502`, requires `CAP_SCROLLBACK`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0501` | `SCROLLBACK_GET` | C→S | `terminal_ref: TerminalRef`, `anchor: ScrollbackAnchor`, `limit: u16 (1..=512)` |
| `0x0502` | `SCROLLBACK_PAGE` | S→C | `terminal_ref: TerminalRef`, `total_lines: u32`, `offset_from_bottom: u32`, `history_epoch: u64 (>=1)`, `earliest_line_id: u64 (>=1)`, `first_line_id: u64 (0 if empty else >=1)`, `truncated_lines: u64`, `flags: ScrollbackPageFlags (u16)`, `cols: u16`, `row_count: u16`, `rows: [GridRow; row_count]` |

- **`ScrollbackAnchor`:** `0 + u32` (`OffsetFromBottom(offset)`), `1 + u64 (>=1)` (`BeforeLineId(line_id)` — rows strictly older than `line_id`), `2 + u64 (>=1)` (`FromLineId(line_id)` — rows starting at/after `line_id`).
- **`ScrollbackPageFlags` (`u16` bitmask):** `0x0001` (`HAS_MORE_OLDER`), `0x0002` (`HISTORY_TRUNCATED`), `0x0004` (`ANCHOR_EVICTED`), `0x0008` (`ALT_SCREEN_ACTIVE`). Reserved bits MUST be `0`.
- **On-Demand & Invariants:** Scrollback rows are NEVER transmitted on normal redraws (`GRID_SNAPSHOT`/`GRID_UPDATE` carry only the `scrollback_lines` count). Queries are scoped strictly to the live `(terminal_id, incarnation)`. Returned `rows[i]` has stable anchor `first_line_id + i` within `history_epoch` (which increments on resize reflow or history clear). While on the alternate screen, `SCROLLBACK_PAGE` returns `0` rows with `ALT_SCREEN_ACTIVE` set while preserving primary scrollback intact.

### 7.7 Capability-Gated Ordered Terminal Events & UI Inputs (`0x0601..=0x0603`)

| Opcode | Name | Dir | Required Capability | Payload Fields |
| --- | --- | --- | --- | --- |
| `0x0601` | `TERMINAL_EVENT` | S→C | Per event variant | `terminal_ref: TerminalRef`, `event_seq: u64 (>=1, strictly monotonic)`, `event: TerminalEvent` |
| `0x0602` | `INPUT_MOUSE` | C→S | `CAP_EVENTS_MOUSE` | `terminal_ref`, `kind: u8`, `button: MouseButton`, `col: u16`, `row: u16`, `modifiers: u8` |
| `0x0603` | `INPUT_FOCUS` | C→S | `CAP_EVENTS_FOCUS` | `terminal_ref`, `focused: bool` |

`TerminalEvent` variants (ordered one-shot delivery via monotonic `event_seq` on a channel separate from coalesced visual updates):
1. `Bell` (`tag = 1`, `CAP_EVENTS_BELL`)
2. `ClipboardSet { target: u8 (0=Clipboard, 1=Primary, 2=Secondary), data: bytes_u32(<=256 KiB) }` (`tag = 2`, `CAP_EVENTS_CLIPBOARD`)
3. `Progress { state: u8 (0=Hidden, 1=Normal, 2=Error, 3=Indeterminate, 4=Paused), percent: u8 (0..=100) }` (`tag = 3`, `CAP_EVENTS_PROGRESS`)
4. `HyperlinkDefine { hyperlink_id: u32 (!=0), uri: str_u16(<=2048), id_param: Option<str_u16(<=256)> }` (`tag = 4`, `CAP_EVENTS_HYPERLINKS`)
5. `FocusChanged { focused: bool }` (`tag = 5`, `CAP_EVENTS_FOCUS`)
6. `MouseModeChanged { tracking: u8 (0=Off, 1=X10, 2=ButtonEvent, 3=AnyEvent), sgr_encoding: bool }` (`tag = 6`, `CAP_EVENTS_MOUSE`)
7. `OwnershipChanged { owner_connected: bool, is_owner: bool }` (`tag = 7`, `CAP_OWNERSHIP_TAKEOVER` — `is_owner` is stamped per-recipient; `is_owner == true` requires `owner_connected == true`)

**Ordered Event, Resync & Clean Downgrade Rules:**
- One-shot terminal events are delivered only to subscribers with `SubscribeFlags::INCLUDE_EVENTS` and only for variants whose required capability bit was negotiated. Unnegotiated event variants are silently suppressed without protocol errors, preserving monotonic `event_seq` ordering.
- `RESYNC` and fresh `SUBSCRIBE` connections **MUST NEVER** replay prior one-shot side effects (`Bell`, `ClipboardSet`, `Progress`, etc.).
- Clients own clipboard consent and link opening; servers never mutate the host clipboard or launch URLs, and never answer OSC 52 read queries (`?`) with host clipboard data.
- Clients that do not negotiate `CAP_EVENTS_HYPERLINKS` receive `hyperlink_id = 0` on all grid and scrollback cells; clients that do not negotiate `CAP_KITTY_KEYBOARD` receive legacy xterm key encoding and have `KITTY_KEYBOARD_ACTIVE` masked off. `INPUT_MOUSE` and `INPUT_FOCUS` enforce the same interactive ownership rules as `INPUT_*` (`ErrorCode::ReadOnly` for observers/non-owners) and produce zero PTY bytes when the application has not enabled the corresponding reporting mode.

### 7.8 Capability-Gated Terminal Metadata (`0x0701..=0x0703`, requires `CAP_TERMINAL_METADATA`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0701` | `TERMINAL_DESCRIBE` | C→S | `terminal_id: u64`, `incarnation: Option<u64>` |
| `0x0702` | `TERMINAL_DESCRIBE_RESPONSE` | S→C | `details: TerminalDetails` |
| `0x0703` | `TERMINAL_SET_LABELS` | C→S | `terminal_id: u64`, `incarnation: Option<u64>`, `replace: bool`, `set: [(str_u16(1..=128), str_u16(<=1024))]`, `remove: [str_u16(1..=128)]` *(server replies `OK`)* |

#### `TerminalDetails`
`info: TerminalInfo`, `cwd: str_u16(<=4096)`, `shell_pid: Option<u32>`, `foreground_pid: Option<u32>`, `foreground_comm: Option<str_u16(<=256)>`, `argv: [str_u16(<=4096)]`, `labels: [(str_u16(1..=128), str_u16(<=1024))]` (sorted map, max 128 entries), `owner_connected: bool`, `subscriber_count: u32`.

- `cwd` combines OSC 7 / OSC 9;9 / OSC 1337 reports with live OS process lookup (`/proc/<pid>/cwd` on Linux), falling back to the last known or spawn `cwd` when exited/restorable. On graceful daemon shutdown, live `cwd` and grid dimensions are checkpointed to `manifest.json` before terminating children.
- `TERMINAL_SET_LABELS` updates live labels and persists them atomically to `manifest.json` (`replace = true` replaces the entire label map with `set`; `replace = false` deletes `remove` keys and upserts `set` keys).

### 7.9 Capability-Gated Global Lifecycle Push Stream (`0x0801..=0x0803`, requires `CAP_LIFECYCLE_EVENTS`)

| Opcode | Name | Dir | Payload Fields |
| --- | --- | --- | --- |
| `0x0801` | `SUBSCRIBE_LIFECYCLE` | C→S | *(empty; server replies `OK`)* |
| `0x0802` | `UNSUBSCRIBE_LIFECYCLE` | C→S | *(empty; server replies `OK`)* |
| `0x0803` | `LIFECYCLE_EVENT` | S→C | `seq: u64 (>=1, strictly monotonic)`, `event: LifecycleEvent` *(push, `request_id = 0`)* |

`LifecycleEvent` variants:
1. `Created { info: TerminalInfo }` (`tag = 1`)
2. `Respawned { info: TerminalInfo }` (`tag = 2`)
3. `Exited { terminal_ref: TerminalRef, exit_code: Option<i32>, signal: Option<u32> }` (`tag = 3`)
4. `Closed { terminal_ref: TerminalRef }` (`tag = 4`)
5. `TitleChanged { terminal_ref: TerminalRef, title: str_u16(<=512) }` (`tag = 5`)
6. `CwdChanged { terminal_ref: TerminalRef, cwd: str_u16(<=4096) }` (`tag = 6`)

Clients receive no `LIFECYCLE_EVENT` frames until they send `SUBSCRIBE_LIFECYCLE` (idempotent) and stop receiving them after `UNSUBSCRIBE_LIFECYCLE` (idempotent). Calling either opcode without negotiating `CAP_LIFECYCLE_EVENTS` fails with `ErrorCode::CapabilityNotNegotiated`.

---

## 8. Wire Error Codes (`ErrorCode`)

| Code | Name | Meaning |
| --- | --- | --- |
| `1` | `Internal` | Unspecified server error |
| `2` | `UnsupportedVersion` | Frame header or `HELLO` version unsupported |
| `3` | `InvalidFrame` | Framing, truncation, bounds, or decoding failure |
| `4` | `InvalidOpcode` | Unknown opcode or wrong handshake state |
| `5` | `CapabilityNotNegotiated` | Capability-gated opcode/event used without negotiation |
| `6` | `TerminalNotFound` | Unknown `terminal_id` |
| `7` | `IncarnationMismatch` | Stale or mismatched `incarnation` |
| `8` | `InvalidArgument` | Parameter failed validation |
| `9` | `LimitExceeded` | Resource or size bound exceeded |
| `10` | `TerminalExited` | Operation requires a running terminal |
| `11` | `ReadOnly` | Client is a read-only observer or not the active interactive owner |

---

## 9. Golden Binary Fixture Corpus

Checked-in deterministic binary wire streams live in `fixtures/v1/*.hmx` (concatenated raw v1 wire frames):

- `normal_screen_basic.hmx` — `HELLO`/`WELCOME`, normal screen snapshot, ANSI/256-color SGR styles, dirty-row update.
- `alternate_screen_switch.hmx` — Normal → Alternate screen atomic snapshot switch, alt-screen dirty update, return to Normal screen.
- `truecolor_gradient.hmx` — 24-bit RGB foreground, background, and colored curly underlines.
- `wide_cjk_and_wraps.hmx` — Wide CJK (`Wide` + `SpacerTail`), odd-column `SpacerHead` wrap padding, and `WRAPPED` soft-wrapped rows.
- `emoji_graphemes.hmx` — Multi-codepoint UTF-8 grapheme clusters (ZWJ family emoji, regional flags, skin-tone modifiers, combining diacritics).
- `cursor_shapes_and_modes.hmx` — All cursor shapes (`Block`, `Underline`, `Bar`, `HollowBlock`), visibility/blinking toggles, and terminal mode bitmasks.
- `interleaved_streams_and_fragmentation.hmx` — Interleaved multi-terminal streams combining a fragmented `GRID_SNAPSHOT`, an interleaved high-priority `GRID_UPDATE`, and all 6 ordered one-shot `TERMINAL_EVENT` variants.
- `metadata_ownership_and_lifecycle.hmx` — `TerminalState::Restorable`, `TERMINAL_DESCRIBE`/`TERMINAL_SET_LABELS`, `SubscribeFlags::TAKE_OWNERSHIP` + `OwnershipChanged`, and `SUBSCRIBE_LIFECYCLE` pushing all 6 `LifecycleEvent` variants.
