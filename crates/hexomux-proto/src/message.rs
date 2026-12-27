use std::collections::BTreeMap;

use crate::error::{ErrorCode, ProtocolError};
use crate::frame::{fragment_payload, Frame, ReassembledMessage, MAX_FRAME_PAYLOAD_LEN};
use crate::types::{
    decode_labels_map, encode_labels_map, validate_grid_dims, Capabilities, CursorState, DirtyRow,
    GridRow, Incarnation, KeyCode, KeyEventKind, LifecycleEvent, Modifiers, MouseButton,
    MouseEventKind, ScreenKind, ScrollbackAnchor, ScrollbackPageFlags, SignalKind, SubscribeFlags,
    SubscriptionPriority, TerminalDetails, TerminalEvent, TerminalId, TerminalInfo, TerminalModes,
    TerminalRef, TerminalState, WaitStatus, MAX_ARGV_COUNT, MAX_ARG_STR_LEN, MAX_ENV_COUNT,
    MAX_ERROR_MSG_LEN, MAX_LABELS_COUNT, MAX_LABEL_KEY_LEN, MAX_PASTE_LEN, MAX_PEER_NAME_LEN,
    MAX_SCROLLBACK_PAGE_ROWS, MAX_TERMINAL_LIST_LEN, MAX_TEXT_INPUT_LEN, MAX_TITLE_LEN,
};
use crate::wire::{WireReader, WireWriter};

/// Wire Protocol v1 message opcodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum Opcode {
    // 0x0000..=0x00FF: Session / Handshake / Control
    Hello = 0x0001,
    Welcome = 0x0002,
    Ping = 0x0003,
    Pong = 0x0004,
    Ok = 0x0005,
    Error = 0x0006,

    // 0x0100..=0x01FF: Terminal Lifecycle
    TerminalCreate = 0x0101,
    TerminalCreateResponse = 0x0102,
    TerminalList = 0x0103,
    TerminalListResponse = 0x0104,
    TerminalClose = 0x0105,
    TerminalRespawn = 0x0106,
    TerminalRespawnResponse = 0x0107,
    TerminalSignal = 0x0108,
    TerminalWait = 0x0109,
    TerminalWaitResponse = 0x010A,
    TerminalStateChanged = 0x010B,

    // 0x0200..=0x02FF: Subscriptions & Priority
    Subscribe = 0x0201,
    SubscribeResponse = 0x0202,
    Unsubscribe = 0x0203,
    Resync = 0x0204,
    SetPriority = 0x0205,

    // 0x0300..=0x03FF: Grid Frames
    GridSnapshot = 0x0301,
    GridUpdate = 0x0302,

    // 0x0400..=0x04FF: Interactive Input & Resize
    InputText = 0x0401,
    InputKey = 0x0402,
    InputPaste = 0x0403,
    InputRaw = 0x0404,
    Resize = 0x0405,

    // 0x0500..=0x05FF: Capability-Gated Scrollback History
    ScrollbackGet = 0x0501,
    ScrollbackPage = 0x0502,

    // 0x0600..=0x06FF: Capability-Gated Ordered Terminal Events & UI Inputs
    TerminalEvent = 0x0601,
    InputMouse = 0x0602,
    InputFocus = 0x0603,

    // 0x0700..=0x07FF: Capability-Gated Terminal Metadata
    TerminalDescribe = 0x0701,
    TerminalDescribeResponse = 0x0702,
    TerminalSetLabels = 0x0703,

    // 0x0800..=0x08FF: Capability-Gated Global Lifecycle Push Stream
    SubscribeLifecycle = 0x0801,
    UnsubscribeLifecycle = 0x0802,
    LifecycleEvent = 0x0803,
}

impl Opcode {
    pub const fn to_u16(self) -> u16 {
        self as u16
    }

    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            0x0001 => Some(Self::Hello),
            0x0002 => Some(Self::Welcome),
            0x0003 => Some(Self::Ping),
            0x0004 => Some(Self::Pong),
            0x0005 => Some(Self::Ok),
            0x0006 => Some(Self::Error),
            0x0101 => Some(Self::TerminalCreate),
            0x0102 => Some(Self::TerminalCreateResponse),
            0x0103 => Some(Self::TerminalList),
            0x0104 => Some(Self::TerminalListResponse),
            0x0105 => Some(Self::TerminalClose),
            0x0106 => Some(Self::TerminalRespawn),
            0x0107 => Some(Self::TerminalRespawnResponse),
            0x0108 => Some(Self::TerminalSignal),
            0x0109 => Some(Self::TerminalWait),
            0x010A => Some(Self::TerminalWaitResponse),
            0x010B => Some(Self::TerminalStateChanged),
            0x0201 => Some(Self::Subscribe),
            0x0202 => Some(Self::SubscribeResponse),
            0x0203 => Some(Self::Unsubscribe),
            0x0204 => Some(Self::Resync),
            0x0205 => Some(Self::SetPriority),
            0x0301 => Some(Self::GridSnapshot),
            0x0302 => Some(Self::GridUpdate),
            0x0401 => Some(Self::InputText),
            0x0402 => Some(Self::InputKey),
            0x0403 => Some(Self::InputPaste),
            0x0404 => Some(Self::InputRaw),
            0x0405 => Some(Self::Resize),
            0x0501 => Some(Self::ScrollbackGet),
            0x0502 => Some(Self::ScrollbackPage),
            0x0601 => Some(Self::TerminalEvent),
            0x0602 => Some(Self::InputMouse),
            0x0603 => Some(Self::InputFocus),
            0x0701 => Some(Self::TerminalDescribe),
            0x0702 => Some(Self::TerminalDescribeResponse),
            0x0703 => Some(Self::TerminalSetLabels),
            0x0801 => Some(Self::SubscribeLifecycle),
            0x0802 => Some(Self::UnsubscribeLifecycle),
            0x0803 => Some(Self::LifecycleEvent),
            _ => None,
        }
    }
}

/// Complete set of Wire Protocol v1 messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    // --- Control / Handshake ---
    Hello {
        client_min_version: u16,
        client_max_version: u16,
        capabilities: Capabilities,
        max_frame_payload_len: u32,
        client_name: String,
    },
    Welcome {
        negotiated_version: u16,
        server_capabilities: Capabilities,
        negotiated_capabilities: Capabilities,
        max_frame_payload_len: u32,
        max_paste_len: u32,
        server_name: String,
        server_instance_id: u64,
    },
    Ping {
        nonce: u64,
        timestamp_us: u64,
    },
    Pong {
        nonce: u64,
        timestamp_us: u64,
    },
    Ok,
    Error {
        code: ErrorCode,
        terminal_ref: Option<TerminalRef>,
        message: String,
    },

    // --- Terminal Lifecycle ---
    TerminalCreate {
        cols: u16,
        rows: u16,
        argv: Vec<String>,
        cwd: Option<String>,
        env: Vec<(String, String)>,
    },
    TerminalCreateResponse {
        info: TerminalInfo,
    },
    TerminalList,
    TerminalListResponse {
        terminals: Vec<TerminalInfo>,
    },
    TerminalClose {
        terminal_ref: TerminalRef,
        force: bool,
    },
    TerminalRespawn {
        terminal_ref: TerminalRef,
        argv: Vec<String>,
        cwd: Option<String>,
        env: Vec<(String, String)>,
    },
    TerminalRespawnResponse {
        info: TerminalInfo,
    },
    TerminalSignal {
        terminal_ref: TerminalRef,
        signal: SignalKind,
    },
    TerminalWait {
        terminal_ref: TerminalRef,
        timeout_ms: u32,
    },
    TerminalWaitResponse {
        terminal_ref: TerminalRef,
        status: WaitStatus,
    },
    TerminalStateChanged {
        terminal_ref: TerminalRef,
        state: TerminalState,
    },

    // --- Subscriptions ---
    Subscribe {
        terminal_id: TerminalId,
        /// `None` subscribes to the latest incarnation; `Some` requires exact incarnation.
        incarnation: Option<Incarnation>,
        priority: SubscriptionPriority,
        max_fps: u16,
        flags: SubscribeFlags,
    },
    SubscribeResponse {
        terminal_ref: TerminalRef,
        priority: SubscriptionPriority,
        effective_max_fps: u16,
    },
    Unsubscribe {
        terminal_id: TerminalId,
    },
    Resync {
        terminal_ref: TerminalRef,
        last_seen_seq: u64,
    },
    SetPriority {
        terminal_id: TerminalId,
        priority: SubscriptionPriority,
        max_fps: u16,
    },

    // --- Grid Frames ---
    GridSnapshot {
        terminal_ref: TerminalRef,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: String,
        scrollback_lines: u32,
        rows_data: Vec<GridRow>,
    },
    GridUpdate {
        terminal_ref: TerminalRef,
        base_seq: u64,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: Option<String>,
        scrollback_lines: u32,
        dirty_rows: Vec<DirtyRow>,
    },

    // --- Interactive Input & Resize ---
    InputText {
        terminal_ref: TerminalRef,
        text: String,
    },
    InputKey {
        terminal_ref: TerminalRef,
        key: KeyCode,
        modifiers: Modifiers,
        event_kind: KeyEventKind,
    },
    InputPaste {
        terminal_ref: TerminalRef,
        data: Vec<u8>,
    },
    InputRaw {
        terminal_ref: TerminalRef,
        bytes: Vec<u8>,
    },
    Resize {
        terminal_ref: TerminalRef,
        cols: u16,
        rows: u16,
        cell_width_px: u16,
        cell_height_px: u16,
    },

    // --- Capability-Gated Scrollback ---
    ScrollbackGet {
        terminal_ref: TerminalRef,
        anchor: ScrollbackAnchor,
        limit: u16,
    },
    ScrollbackPage {
        terminal_ref: TerminalRef,
        total_lines: u32,
        offset_from_bottom: u32,
        history_epoch: u64,
        earliest_line_id: u64,
        first_line_id: u64,
        truncated_lines: u64,
        flags: ScrollbackPageFlags,
        cols: u16,
        rows: Vec<GridRow>,
    },

    // --- Capability-Gated Ordered Terminal Events & UI Inputs ---
    TerminalEvent {
        terminal_ref: TerminalRef,
        event_seq: u64,
        event: TerminalEvent,
    },
    InputMouse {
        terminal_ref: TerminalRef,
        kind: MouseEventKind,
        button: MouseButton,
        col: u16,
        row: u16,
        modifiers: Modifiers,
    },
    InputFocus {
        terminal_ref: TerminalRef,
        focused: bool,
    },

    // --- Capability-Gated Terminal Metadata ---
    TerminalDescribe {
        terminal_id: TerminalId,
        /// `None` describes the current incarnation; `Some` enforces an exact incarnation match.
        incarnation: Option<Incarnation>,
    },
    TerminalDescribeResponse {
        details: TerminalDetails,
    },
    TerminalSetLabels {
        terminal_id: TerminalId,
        /// `None` targets the current incarnation; `Some` enforces an exact incarnation match.
        incarnation: Option<Incarnation>,
        /// If `true`, replaces all existing labels with `set` (`remove` is ignored).
        /// If `false`, merges `set` and deletes keys listed in `remove`.
        replace: bool,
        set: BTreeMap<String, String>,
        remove: Vec<String>,
    },

    // --- Capability-Gated Global Lifecycle Push Stream ---
    SubscribeLifecycle,
    UnsubscribeLifecycle,
    LifecycleEvent {
        seq: u64,
        event: LifecycleEvent,
    },
}

impl Message {
    pub const fn opcode(&self) -> Opcode {
        match self {
            Self::Hello { .. } => Opcode::Hello,
            Self::Welcome { .. } => Opcode::Welcome,
            Self::Ping { .. } => Opcode::Ping,
            Self::Pong { .. } => Opcode::Pong,
            Self::Ok => Opcode::Ok,
            Self::Error { .. } => Opcode::Error,
            Self::TerminalCreate { .. } => Opcode::TerminalCreate,
            Self::TerminalCreateResponse { .. } => Opcode::TerminalCreateResponse,
            Self::TerminalList => Opcode::TerminalList,
            Self::TerminalListResponse { .. } => Opcode::TerminalListResponse,
            Self::TerminalClose { .. } => Opcode::TerminalClose,
            Self::TerminalRespawn { .. } => Opcode::TerminalRespawn,
            Self::TerminalRespawnResponse { .. } => Opcode::TerminalRespawnResponse,
            Self::TerminalSignal { .. } => Opcode::TerminalSignal,
            Self::TerminalWait { .. } => Opcode::TerminalWait,
            Self::TerminalWaitResponse { .. } => Opcode::TerminalWaitResponse,
            Self::TerminalStateChanged { .. } => Opcode::TerminalStateChanged,
            Self::Subscribe { .. } => Opcode::Subscribe,
            Self::SubscribeResponse { .. } => Opcode::SubscribeResponse,
            Self::Unsubscribe { .. } => Opcode::Unsubscribe,
            Self::Resync { .. } => Opcode::Resync,
            Self::SetPriority { .. } => Opcode::SetPriority,
            Self::GridSnapshot { .. } => Opcode::GridSnapshot,
            Self::GridUpdate { .. } => Opcode::GridUpdate,
            Self::InputText { .. } => Opcode::InputText,
            Self::InputKey { .. } => Opcode::InputKey,
            Self::InputPaste { .. } => Opcode::InputPaste,
            Self::InputRaw { .. } => Opcode::InputRaw,
            Self::Resize { .. } => Opcode::Resize,
            Self::ScrollbackGet { .. } => Opcode::ScrollbackGet,
            Self::ScrollbackPage { .. } => Opcode::ScrollbackPage,
            Self::TerminalEvent { .. } => Opcode::TerminalEvent,
            Self::InputMouse { .. } => Opcode::InputMouse,
            Self::InputFocus { .. } => Opcode::InputFocus,
            Self::TerminalDescribe { .. } => Opcode::TerminalDescribe,
            Self::TerminalDescribeResponse { .. } => Opcode::TerminalDescribeResponse,
            Self::TerminalSetLabels { .. } => Opcode::TerminalSetLabels,
            Self::SubscribeLifecycle => Opcode::SubscribeLifecycle,
            Self::UnsubscribeLifecycle => Opcode::UnsubscribeLifecycle,
            Self::LifecycleEvent { .. } => Opcode::LifecycleEvent,
        }
    }

    /// Capability bit(s) that MUST have been negotiated for this message to be valid.
    pub const fn required_capability(&self) -> Capabilities {
        match self {
            Self::Subscribe { flags, .. } if flags.takes_ownership() => {
                Capabilities::OWNERSHIP_TAKEOVER
            }
            Self::ScrollbackGet { .. } | Self::ScrollbackPage { .. } => Capabilities::SCROLLBACK,
            Self::TerminalEvent { event, .. } => event.required_capability(),
            Self::InputMouse { .. } => Capabilities::EVENTS_MOUSE,
            Self::InputFocus { .. } => Capabilities::EVENTS_FOCUS,
            Self::TerminalDescribe { .. }
            | Self::TerminalDescribeResponse { .. }
            | Self::TerminalSetLabels { .. } => Capabilities::TERMINAL_METADATA,
            Self::SubscribeLifecycle | Self::UnsubscribeLifecycle | Self::LifecycleEvent { .. } => {
                Capabilities::LIFECYCLE_EVENTS
            }
            _ => Capabilities::NONE,
        }
    }

    /// Encode this message's payload bytes (excluding the 20-byte frame header).
    pub fn encode_payload(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut w = WireWriter::with_capacity(128);
        match self {
            Self::Hello {
                client_min_version,
                client_max_version,
                capabilities,
                max_frame_payload_len,
                client_name,
            } => {
                w.write_u16(*client_min_version);
                w.write_u16(*client_max_version);
                w.write_u64(capabilities.0);
                w.write_u32(*max_frame_payload_len);
                w.write_str_u16("client_name", client_name, MAX_PEER_NAME_LEN)?;
            }
            Self::Welcome {
                negotiated_version,
                server_capabilities,
                negotiated_capabilities,
                max_frame_payload_len,
                max_paste_len,
                server_name,
                server_instance_id,
            } => {
                w.write_u16(*negotiated_version);
                w.write_u64(server_capabilities.0);
                w.write_u64(negotiated_capabilities.0);
                w.write_u32(*max_frame_payload_len);
                w.write_u32(*max_paste_len);
                w.write_str_u16("server_name", server_name, MAX_PEER_NAME_LEN)?;
                w.write_u64(*server_instance_id);
            }
            Self::Ping {
                nonce,
                timestamp_us,
            }
            | Self::Pong {
                nonce,
                timestamp_us,
            } => {
                w.write_u64(*nonce);
                w.write_u64(*timestamp_us);
            }
            Self::Ok
            | Self::TerminalList
            | Self::SubscribeLifecycle
            | Self::UnsubscribeLifecycle => {}
            Self::Error {
                code,
                terminal_ref,
                message,
            } => {
                w.write_u16(code.to_u16());
                match terminal_ref {
                    Some(tr) => {
                        w.write_bool(true);
                        tr.encode(&mut w);
                    }
                    None => w.write_bool(false),
                }
                w.write_str_u16("error.message", message, MAX_ERROR_MSG_LEN)?;
            }
            Self::TerminalCreate {
                cols,
                rows,
                argv,
                cwd,
                env,
            } => {
                validate_grid_dims(*cols, *rows)?;
                w.write_u16(*cols);
                w.write_u16(*rows);
                encode_spawn_params(&mut w, argv, cwd.as_deref(), env)?;
            }
            Self::TerminalCreateResponse { info } | Self::TerminalRespawnResponse { info } => {
                info.encode(&mut w)?;
            }
            Self::TerminalListResponse { terminals } => {
                if terminals.len() > MAX_TERMINAL_LIST_LEN {
                    return Err(ProtocolError::LimitExceeded {
                        field: "terminals",
                        len: terminals.len(),
                        max: MAX_TERMINAL_LIST_LEN,
                    });
                }
                w.write_u32(terminals.len() as u32);
                for info in terminals {
                    info.encode(&mut w)?;
                }
            }
            Self::TerminalClose {
                terminal_ref,
                force,
            } => {
                terminal_ref.encode(&mut w);
                w.write_bool(*force);
            }
            Self::TerminalRespawn {
                terminal_ref,
                argv,
                cwd,
                env,
            } => {
                terminal_ref.encode(&mut w);
                encode_spawn_params(&mut w, argv, cwd.as_deref(), env)?;
            }
            Self::TerminalSignal {
                terminal_ref,
                signal,
            } => {
                terminal_ref.encode(&mut w);
                signal.encode(&mut w);
            }
            Self::TerminalWait {
                terminal_ref,
                timeout_ms,
            } => {
                terminal_ref.encode(&mut w);
                w.write_u32(*timeout_ms);
            }
            Self::TerminalWaitResponse {
                terminal_ref,
                status,
            } => {
                terminal_ref.encode(&mut w);
                status.encode(&mut w);
            }
            Self::TerminalStateChanged {
                terminal_ref,
                state,
            } => {
                terminal_ref.encode(&mut w);
                state.encode(&mut w);
            }
            Self::Subscribe {
                terminal_id,
                incarnation,
                priority,
                max_fps,
                flags,
            } => {
                flags.validate()?;
                w.write_u64(terminal_id.0);
                match incarnation {
                    Some(inc) => {
                        w.write_bool(true);
                        w.write_u64(inc.0);
                    }
                    None => w.write_bool(false),
                }
                w.write_u8(priority.to_u8());
                w.write_u16(*max_fps);
                w.write_u16(flags.0);
            }
            Self::SubscribeResponse {
                terminal_ref,
                priority,
                effective_max_fps,
            } => {
                terminal_ref.encode(&mut w);
                w.write_u8(priority.to_u8());
                w.write_u16(*effective_max_fps);
            }
            Self::Unsubscribe { terminal_id } => {
                w.write_u64(terminal_id.0);
            }
            Self::Resync {
                terminal_ref,
                last_seen_seq,
            } => {
                terminal_ref.encode(&mut w);
                w.write_u64(*last_seen_seq);
            }
            Self::SetPriority {
                terminal_id,
                priority,
                max_fps,
            } => {
                w.write_u64(terminal_id.0);
                w.write_u8(priority.to_u8());
                w.write_u16(*max_fps);
            }
            Self::GridSnapshot {
                terminal_ref,
                frame_seq,
                cols,
                rows,
                screen,
                cursor,
                modes,
                title,
                scrollback_lines,
                rows_data,
            } => {
                validate_grid_dims(*cols, *rows)?;
                if *frame_seq == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "frame_seq",
                        detail: "frame_seq must be >= 1".into(),
                    });
                }
                if rows_data.len() != usize::from(*rows) {
                    return Err(ProtocolError::InvalidValue {
                        field: "rows_data",
                        detail: format!("snapshot has {} rows, expected {}", rows_data.len(), rows),
                    });
                }
                terminal_ref.encode(&mut w);
                w.write_u64(*frame_seq);
                w.write_u16(*cols);
                w.write_u16(*rows);
                w.write_u8(*screen as u8);
                cursor.encode(&mut w);
                w.write_u32(modes.0);
                w.write_str_u16("title", title, MAX_TITLE_LEN)?;
                w.write_u32(*scrollback_lines);
                for row in rows_data {
                    row.encode(*cols, &mut w)?;
                }
            }
            Self::GridUpdate {
                terminal_ref,
                base_seq,
                frame_seq,
                cols,
                rows,
                screen,
                cursor,
                modes,
                title,
                scrollback_lines,
                dirty_rows,
            } => {
                validate_grid_dims(*cols, *rows)?;
                if *base_seq == 0 || *frame_seq <= *base_seq {
                    return Err(ProtocolError::InvalidValue {
                        field: "frame_seq",
                        detail: format!(
                            "grid update requires 1 <= base_seq ({base_seq}) < frame_seq ({frame_seq})"
                        ),
                    });
                }
                if dirty_rows.len() > usize::from(*rows) {
                    return Err(ProtocolError::LimitExceeded {
                        field: "dirty_rows",
                        len: dirty_rows.len(),
                        max: usize::from(*rows),
                    });
                }
                terminal_ref.encode(&mut w);
                w.write_u64(*base_seq);
                w.write_u64(*frame_seq);
                w.write_u16(*cols);
                w.write_u16(*rows);
                w.write_u8(*screen as u8);
                cursor.encode(&mut w);
                w.write_u32(modes.0);
                w.write_opt_str_u16("title", title.as_deref(), MAX_TITLE_LEN)?;
                w.write_u32(*scrollback_lines);
                w.write_u16(dirty_rows.len() as u16);
                for dirty in dirty_rows {
                    if dirty.row_index >= *rows {
                        return Err(ProtocolError::InvalidValue {
                            field: "dirty_row.row_index",
                            detail: format!("row_index {} >= rows {}", dirty.row_index, rows),
                        });
                    }
                    w.write_u16(dirty.row_index);
                    dirty.row.encode(*cols, &mut w)?;
                }
            }
            Self::InputText { terminal_ref, text } => {
                terminal_ref.encode(&mut w);
                w.write_str_u32("input.text", text, MAX_TEXT_INPUT_LEN)?;
            }
            Self::InputKey {
                terminal_ref,
                key,
                modifiers,
                event_kind,
            } => {
                modifiers.validate()?;
                terminal_ref.encode(&mut w);
                key.encode(&mut w)?;
                w.write_u8(modifiers.0);
                w.write_u8(*event_kind as u8);
            }
            Self::InputPaste { terminal_ref, data } => {
                terminal_ref.encode(&mut w);
                w.write_bytes_u32("input.paste", data, MAX_PASTE_LEN)?;
            }
            Self::InputRaw {
                terminal_ref,
                bytes,
            } => {
                terminal_ref.encode(&mut w);
                w.write_bytes_u32("input.raw", bytes, MAX_TEXT_INPUT_LEN)?;
            }
            Self::Resize {
                terminal_ref,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } => {
                validate_grid_dims(*cols, *rows)?;
                terminal_ref.encode(&mut w);
                w.write_u16(*cols);
                w.write_u16(*rows);
                w.write_u16(*cell_width_px);
                w.write_u16(*cell_height_px);
            }
            Self::ScrollbackGet {
                terminal_ref,
                anchor,
                limit,
            } => {
                if *limit == 0 || *limit > MAX_SCROLLBACK_PAGE_ROWS {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.limit",
                        detail: format!(
                            "limit {limit} outside valid range 1..={MAX_SCROLLBACK_PAGE_ROWS}"
                        ),
                    });
                }
                terminal_ref.encode(&mut w);
                anchor.encode(&mut w)?;
                w.write_u16(*limit);
            }
            Self::ScrollbackPage {
                terminal_ref,
                total_lines,
                offset_from_bottom,
                history_epoch,
                earliest_line_id,
                first_line_id,
                truncated_lines,
                flags,
                cols,
                rows,
            } => {
                validate_grid_dims(*cols, 1)?;
                flags.validate()?;
                if *history_epoch == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.history_epoch",
                        detail: "history_epoch must be >= 1".into(),
                    });
                }
                if *earliest_line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.earliest_line_id",
                        detail: "earliest_line_id must be >= 1".into(),
                    });
                }
                if rows.is_empty() && *first_line_id != 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.first_line_id",
                        detail: "first_line_id must be 0 when rows is empty".into(),
                    });
                }
                if !rows.is_empty() && *first_line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.first_line_id",
                        detail: "first_line_id must be >= 1 when rows is non-empty".into(),
                    });
                }
                if rows.len() > usize::from(MAX_SCROLLBACK_PAGE_ROWS) {
                    return Err(ProtocolError::LimitExceeded {
                        field: "scrollback.rows",
                        len: rows.len(),
                        max: usize::from(MAX_SCROLLBACK_PAGE_ROWS),
                    });
                }
                terminal_ref.encode(&mut w);
                w.write_u32(*total_lines);
                w.write_u32(*offset_from_bottom);
                w.write_u64(*history_epoch);
                w.write_u64(*earliest_line_id);
                w.write_u64(*first_line_id);
                w.write_u64(*truncated_lines);
                w.write_u16(flags.0);
                w.write_u16(*cols);
                w.write_u16(rows.len() as u16);
                for row in rows {
                    row.encode(*cols, &mut w)?;
                }
            }
            Self::TerminalEvent {
                terminal_ref,
                event_seq,
                event,
            } => {
                if *event_seq == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "event_seq",
                        detail: "event_seq must be >= 1".into(),
                    });
                }
                terminal_ref.encode(&mut w);
                w.write_u64(*event_seq);
                event.encode(&mut w)?;
            }
            Self::InputMouse {
                terminal_ref,
                kind,
                button,
                col,
                row,
                modifiers,
            } => {
                modifiers.validate()?;
                terminal_ref.encode(&mut w);
                w.write_u8(*kind as u8);
                button.encode(&mut w);
                w.write_u16(*col);
                w.write_u16(*row);
                w.write_u8(modifiers.0);
            }
            Self::InputFocus {
                terminal_ref,
                focused,
            } => {
                terminal_ref.encode(&mut w);
                w.write_bool(*focused);
            }
            Self::TerminalDescribe {
                terminal_id,
                incarnation,
            } => {
                w.write_u64(terminal_id.0);
                match incarnation {
                    Some(inc) => {
                        w.write_bool(true);
                        w.write_u64(inc.0);
                    }
                    None => w.write_bool(false),
                }
            }
            Self::TerminalDescribeResponse { details } => {
                details.encode(&mut w)?;
            }
            Self::TerminalSetLabels {
                terminal_id,
                incarnation,
                replace,
                set,
                remove,
            } => {
                w.write_u64(terminal_id.0);
                match incarnation {
                    Some(inc) => {
                        w.write_bool(true);
                        w.write_u64(inc.0);
                    }
                    None => w.write_bool(false),
                }
                w.write_bool(*replace);
                encode_labels_map(&mut w, set)?;
                if remove.len() > MAX_LABELS_COUNT {
                    return Err(ProtocolError::LimitExceeded {
                        field: "labels.remove",
                        len: remove.len(),
                        max: MAX_LABELS_COUNT,
                    });
                }
                w.write_u16(remove.len() as u16);
                for key in remove {
                    if key.is_empty() {
                        return Err(ProtocolError::InvalidValue {
                            field: "labels.remove[]",
                            detail: "label key must be non-empty".into(),
                        });
                    }
                    w.write_str_u16("labels.remove[]", key, MAX_LABEL_KEY_LEN)?;
                }
            }
            Self::LifecycleEvent { seq, event } => {
                if *seq == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "lifecycle.seq",
                        detail: "lifecycle seq must be >= 1".into(),
                    });
                }
                w.write_u64(*seq);
                event.encode(&mut w)?;
            }
        }
        Ok(w.into_bytes())
    }

    /// Decode a message payload given its opcode, rejecting any malformed fields or trailing bytes.
    pub fn decode_payload(opcode: Opcode, bytes: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = WireReader::new(bytes);
        let msg = match opcode {
            Opcode::Hello => Self::Hello {
                client_min_version: r.read_u16()?,
                client_max_version: r.read_u16()?,
                capabilities: Capabilities(r.read_u64()?),
                max_frame_payload_len: r.read_u32()?,
                client_name: r.read_str_u16("client_name", MAX_PEER_NAME_LEN)?,
            },
            Opcode::Welcome => Self::Welcome {
                negotiated_version: r.read_u16()?,
                server_capabilities: Capabilities(r.read_u64()?),
                negotiated_capabilities: Capabilities(r.read_u64()?),
                max_frame_payload_len: r.read_u32()?,
                max_paste_len: r.read_u32()?,
                server_name: r.read_str_u16("server_name", MAX_PEER_NAME_LEN)?,
                server_instance_id: r.read_u64()?,
            },
            Opcode::Ping => Self::Ping {
                nonce: r.read_u64()?,
                timestamp_us: r.read_u64()?,
            },
            Opcode::Pong => Self::Pong {
                nonce: r.read_u64()?,
                timestamp_us: r.read_u64()?,
            },
            Opcode::Ok => Self::Ok,
            Opcode::Error => {
                let raw_code = r.read_u16()?;
                let code =
                    ErrorCode::from_u16(raw_code).ok_or_else(|| ProtocolError::InvalidValue {
                        field: "error.code",
                        detail: format!("unknown error code {raw_code}"),
                    })?;
                let terminal_ref = if r.read_bool("error.has_terminal_ref")? {
                    Some(TerminalRef::decode(&mut r)?)
                } else {
                    None
                };
                let message = r.read_str_u16("error.message", MAX_ERROR_MSG_LEN)?;
                Self::Error {
                    code,
                    terminal_ref,
                    message,
                }
            }
            Opcode::TerminalCreate => {
                let cols = r.read_u16()?;
                let rows = r.read_u16()?;
                validate_grid_dims(cols, rows)?;
                let (argv, cwd, env) = decode_spawn_params(&mut r)?;
                Self::TerminalCreate {
                    cols,
                    rows,
                    argv,
                    cwd,
                    env,
                }
            }
            Opcode::TerminalCreateResponse => Self::TerminalCreateResponse {
                info: TerminalInfo::decode(&mut r)?,
            },
            Opcode::TerminalList => Self::TerminalList,
            Opcode::TerminalListResponse => {
                let count = r.read_u32()? as usize;
                if count > MAX_TERMINAL_LIST_LEN {
                    return Err(ProtocolError::LimitExceeded {
                        field: "terminals",
                        len: count,
                        max: MAX_TERMINAL_LIST_LEN,
                    });
                }
                let mut terminals = Vec::with_capacity(count);
                for _ in 0..count {
                    terminals.push(TerminalInfo::decode(&mut r)?);
                }
                Self::TerminalListResponse { terminals }
            }
            Opcode::TerminalClose => Self::TerminalClose {
                terminal_ref: TerminalRef::decode(&mut r)?,
                force: r.read_bool("close.force")?,
            },
            Opcode::TerminalRespawn => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let (argv, cwd, env) = decode_spawn_params(&mut r)?;
                Self::TerminalRespawn {
                    terminal_ref,
                    argv,
                    cwd,
                    env,
                }
            }
            Opcode::TerminalRespawnResponse => Self::TerminalRespawnResponse {
                info: TerminalInfo::decode(&mut r)?,
            },
            Opcode::TerminalSignal => Self::TerminalSignal {
                terminal_ref: TerminalRef::decode(&mut r)?,
                signal: SignalKind::decode(&mut r)?,
            },
            Opcode::TerminalWait => Self::TerminalWait {
                terminal_ref: TerminalRef::decode(&mut r)?,
                timeout_ms: r.read_u32()?,
            },
            Opcode::TerminalWaitResponse => Self::TerminalWaitResponse {
                terminal_ref: TerminalRef::decode(&mut r)?,
                status: WaitStatus::decode(&mut r)?,
            },
            Opcode::TerminalStateChanged => Self::TerminalStateChanged {
                terminal_ref: TerminalRef::decode(&mut r)?,
                state: TerminalState::decode(&mut r)?,
            },
            Opcode::Subscribe => {
                let terminal_id = TerminalId(r.read_u64()?);
                let incarnation = if r.read_bool("subscribe.has_incarnation")? {
                    Some(Incarnation(r.read_u64()?))
                } else {
                    None
                };
                let priority = SubscriptionPriority::from_u8(r.read_u8()?)?;
                let max_fps = r.read_u16()?;
                let flags = SubscribeFlags(r.read_u16()?);
                flags.validate()?;
                Self::Subscribe {
                    terminal_id,
                    incarnation,
                    priority,
                    max_fps,
                    flags,
                }
            }
            Opcode::SubscribeResponse => Self::SubscribeResponse {
                terminal_ref: TerminalRef::decode(&mut r)?,
                priority: SubscriptionPriority::from_u8(r.read_u8()?)?,
                effective_max_fps: r.read_u16()?,
            },
            Opcode::Unsubscribe => Self::Unsubscribe {
                terminal_id: TerminalId(r.read_u64()?),
            },
            Opcode::Resync => Self::Resync {
                terminal_ref: TerminalRef::decode(&mut r)?,
                last_seen_seq: r.read_u64()?,
            },
            Opcode::SetPriority => Self::SetPriority {
                terminal_id: TerminalId(r.read_u64()?),
                priority: SubscriptionPriority::from_u8(r.read_u8()?)?,
                max_fps: r.read_u16()?,
            },
            Opcode::GridSnapshot => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let frame_seq = r.read_u64()?;
                if frame_seq == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "frame_seq",
                        detail: "frame_seq must be >= 1".into(),
                    });
                }
                let cols = r.read_u16()?;
                let rows = r.read_u16()?;
                validate_grid_dims(cols, rows)?;
                let screen = ScreenKind::from_u8(r.read_u8()?)?;
                let cursor = CursorState::decode(&mut r)?;
                let modes = TerminalModes(r.read_u32()?);
                let title = r.read_str_u16("title", MAX_TITLE_LEN)?;
                let scrollback_lines = r.read_u32()?;
                let mut rows_data = Vec::with_capacity(usize::from(rows));
                for _ in 0..rows {
                    rows_data.push(GridRow::decode(cols, &mut r)?);
                }
                Self::GridSnapshot {
                    terminal_ref,
                    frame_seq,
                    cols,
                    rows,
                    screen,
                    cursor,
                    modes,
                    title,
                    scrollback_lines,
                    rows_data,
                }
            }
            Opcode::GridUpdate => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let base_seq = r.read_u64()?;
                let frame_seq = r.read_u64()?;
                if base_seq == 0 || frame_seq <= base_seq {
                    return Err(ProtocolError::InvalidValue {
                        field: "frame_seq",
                        detail: format!(
                            "grid update requires 1 <= base_seq ({base_seq}) < frame_seq ({frame_seq})"
                        ),
                    });
                }
                let cols = r.read_u16()?;
                let rows = r.read_u16()?;
                validate_grid_dims(cols, rows)?;
                let screen = ScreenKind::from_u8(r.read_u8()?)?;
                let cursor = CursorState::decode(&mut r)?;
                let modes = TerminalModes(r.read_u32()?);
                let title = r.read_opt_str_u16("title", MAX_TITLE_LEN)?;
                let scrollback_lines = r.read_u32()?;
                let dirty_count = usize::from(r.read_u16()?);
                if dirty_count > usize::from(rows) {
                    return Err(ProtocolError::LimitExceeded {
                        field: "dirty_rows",
                        len: dirty_count,
                        max: usize::from(rows),
                    });
                }
                let mut dirty_rows = Vec::with_capacity(dirty_count);
                for _ in 0..dirty_count {
                    let row_index = r.read_u16()?;
                    if row_index >= rows {
                        return Err(ProtocolError::InvalidValue {
                            field: "dirty_row.row_index",
                            detail: format!("row_index {row_index} >= rows {rows}"),
                        });
                    }
                    let row = GridRow::decode(cols, &mut r)?;
                    dirty_rows.push(DirtyRow { row_index, row });
                }
                Self::GridUpdate {
                    terminal_ref,
                    base_seq,
                    frame_seq,
                    cols,
                    rows,
                    screen,
                    cursor,
                    modes,
                    title,
                    scrollback_lines,
                    dirty_rows,
                }
            }
            Opcode::InputText => Self::InputText {
                terminal_ref: TerminalRef::decode(&mut r)?,
                text: r.read_str_u32("input.text", MAX_TEXT_INPUT_LEN)?,
            },
            Opcode::InputKey => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let key = KeyCode::decode(&mut r)?;
                let modifiers = Modifiers(r.read_u8()?);
                modifiers.validate()?;
                let event_kind = KeyEventKind::from_u8(r.read_u8()?)?;
                Self::InputKey {
                    terminal_ref,
                    key,
                    modifiers,
                    event_kind,
                }
            }
            Opcode::InputPaste => Self::InputPaste {
                terminal_ref: TerminalRef::decode(&mut r)?,
                data: r.read_bytes_u32("input.paste", MAX_PASTE_LEN)?,
            },
            Opcode::InputRaw => Self::InputRaw {
                terminal_ref: TerminalRef::decode(&mut r)?,
                bytes: r.read_bytes_u32("input.raw", MAX_TEXT_INPUT_LEN)?,
            },
            Opcode::Resize => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let cols = r.read_u16()?;
                let rows = r.read_u16()?;
                validate_grid_dims(cols, rows)?;
                let cell_width_px = r.read_u16()?;
                let cell_height_px = r.read_u16()?;
                Self::Resize {
                    terminal_ref,
                    cols,
                    rows,
                    cell_width_px,
                    cell_height_px,
                }
            }
            Opcode::ScrollbackGet => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let anchor = ScrollbackAnchor::decode(&mut r)?;
                let limit = r.read_u16()?;
                if limit == 0 || limit > MAX_SCROLLBACK_PAGE_ROWS {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.limit",
                        detail: format!(
                            "limit {limit} outside valid range 1..={MAX_SCROLLBACK_PAGE_ROWS}"
                        ),
                    });
                }
                Self::ScrollbackGet {
                    terminal_ref,
                    anchor,
                    limit,
                }
            }
            Opcode::ScrollbackPage => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let total_lines = r.read_u32()?;
                let offset_from_bottom = r.read_u32()?;
                let history_epoch = r.read_u64()?;
                if history_epoch == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.history_epoch",
                        detail: "history_epoch must be >= 1".into(),
                    });
                }
                let earliest_line_id = r.read_u64()?;
                if earliest_line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.earliest_line_id",
                        detail: "earliest_line_id must be >= 1".into(),
                    });
                }
                let first_line_id = r.read_u64()?;
                let truncated_lines = r.read_u64()?;
                let flags = ScrollbackPageFlags(r.read_u16()?);
                flags.validate()?;
                let cols = r.read_u16()?;
                validate_grid_dims(cols, 1)?;
                let count = usize::from(r.read_u16()?);
                if count > usize::from(MAX_SCROLLBACK_PAGE_ROWS) {
                    return Err(ProtocolError::LimitExceeded {
                        field: "scrollback.rows",
                        len: count,
                        max: usize::from(MAX_SCROLLBACK_PAGE_ROWS),
                    });
                }
                if count == 0 && first_line_id != 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.first_line_id",
                        detail: "first_line_id must be 0 when rows is empty".into(),
                    });
                }
                if count > 0 && first_line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.first_line_id",
                        detail: "first_line_id must be >= 1 when rows is non-empty".into(),
                    });
                }
                let mut rows = Vec::with_capacity(count);
                for _ in 0..count {
                    rows.push(GridRow::decode(cols, &mut r)?);
                }
                Self::ScrollbackPage {
                    terminal_ref,
                    total_lines,
                    offset_from_bottom,
                    history_epoch,
                    earliest_line_id,
                    first_line_id,
                    truncated_lines,
                    flags,
                    cols,
                    rows,
                }
            }
            Opcode::TerminalEvent => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let event_seq = r.read_u64()?;
                if event_seq == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "event_seq",
                        detail: "event_seq must be >= 1".into(),
                    });
                }
                let event = TerminalEvent::decode(&mut r)?;
                Self::TerminalEvent {
                    terminal_ref,
                    event_seq,
                    event,
                }
            }
            Opcode::InputMouse => {
                let terminal_ref = TerminalRef::decode(&mut r)?;
                let kind = MouseEventKind::from_u8(r.read_u8()?)?;
                let button = MouseButton::decode(&mut r)?;
                let col = r.read_u16()?;
                let row = r.read_u16()?;
                let modifiers = Modifiers(r.read_u8()?);
                modifiers.validate()?;
                Self::InputMouse {
                    terminal_ref,
                    kind,
                    button,
                    col,
                    row,
                    modifiers,
                }
            }
            Opcode::InputFocus => Self::InputFocus {
                terminal_ref: TerminalRef::decode(&mut r)?,
                focused: r.read_bool("focus.focused")?,
            },
            Opcode::TerminalDescribe => {
                let terminal_id = TerminalId(r.read_u64()?);
                let incarnation = if r.read_bool("describe.has_incarnation")? {
                    Some(Incarnation(r.read_u64()?))
                } else {
                    None
                };
                Self::TerminalDescribe {
                    terminal_id,
                    incarnation,
                }
            }
            Opcode::TerminalDescribeResponse => Self::TerminalDescribeResponse {
                details: TerminalDetails::decode(&mut r)?,
            },
            Opcode::TerminalSetLabels => {
                let terminal_id = TerminalId(r.read_u64()?);
                let incarnation = if r.read_bool("set_labels.has_incarnation")? {
                    Some(Incarnation(r.read_u64()?))
                } else {
                    None
                };
                let replace = r.read_bool("set_labels.replace")?;
                let set = decode_labels_map(&mut r)?;
                let remove_count = usize::from(r.read_u16()?);
                if remove_count > MAX_LABELS_COUNT {
                    return Err(ProtocolError::LimitExceeded {
                        field: "labels.remove",
                        len: remove_count,
                        max: MAX_LABELS_COUNT,
                    });
                }
                let mut remove = Vec::with_capacity(remove_count);
                for _ in 0..remove_count {
                    let key = r.read_str_u16("labels.remove[]", MAX_LABEL_KEY_LEN)?;
                    if key.is_empty() {
                        return Err(ProtocolError::InvalidValue {
                            field: "labels.remove[]",
                            detail: "label key must be non-empty".into(),
                        });
                    }
                    remove.push(key);
                }
                Self::TerminalSetLabels {
                    terminal_id,
                    incarnation,
                    replace,
                    set,
                    remove,
                }
            }
            Opcode::SubscribeLifecycle => Self::SubscribeLifecycle,
            Opcode::UnsubscribeLifecycle => Self::UnsubscribeLifecycle,
            Opcode::LifecycleEvent => {
                let seq = r.read_u64()?;
                if seq == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "lifecycle.seq",
                        detail: "lifecycle seq must be >= 1".into(),
                    });
                }
                let event = LifecycleEvent::decode(&mut r)?;
                Self::LifecycleEvent { seq, event }
            }
        };
        r.finish()?;
        Ok(msg)
    }

    /// Encode a message into one or more bounded wire frames (fragmenting if needed).
    pub fn to_frames(
        &self,
        request_id: u32,
        max_frame_payload: u32,
        stream_id: u32,
    ) -> Result<Vec<Frame>, ProtocolError> {
        let payload = self.encode_payload()?;
        fragment_payload(
            self.opcode().to_u16(),
            request_id,
            &payload,
            max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN),
            stream_id,
        )
    }

    /// Encode a `GRID_SNAPSHOT` directly from pre-encoded [`GridRow::encode_wire_bytes`] slices
    /// into one or more bounded wire frames without cloning [`GridRow`] cell vectors.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_grid_snapshot_preencoded_frames<S: AsRef<[u8]>>(
        terminal_ref: TerminalRef,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: &str,
        scrollback_lines: u32,
        preencoded_rows: &[S],
        max_frame_payload: u32,
        stream_id: u32,
    ) -> Result<Vec<Frame>, ProtocolError> {
        validate_grid_dims(cols, rows)?;
        if frame_seq == 0 {
            return Err(ProtocolError::InvalidValue {
                field: "frame_seq",
                detail: "frame_seq must be >= 1".into(),
            });
        }
        if preencoded_rows.len() != usize::from(rows) {
            return Err(ProtocolError::InvalidValue {
                field: "rows_data",
                detail: format!(
                    "snapshot has {} rows, expected {}",
                    preencoded_rows.len(),
                    rows
                ),
            });
        }
        let rows_bytes: usize = preencoded_rows.iter().map(|r| r.as_ref().len()).sum();
        let mut w = WireWriter::with_capacity(64 + title.len() + rows_bytes);
        terminal_ref.encode(&mut w);
        w.write_u64(frame_seq);
        w.write_u16(cols);
        w.write_u16(rows);
        w.write_u8(screen as u8);
        cursor.encode(&mut w);
        w.write_u32(modes.0);
        w.write_str_u16("title", title, MAX_TITLE_LEN)?;
        w.write_u32(scrollback_lines);
        for row_bytes in preencoded_rows {
            w.write_raw(row_bytes.as_ref());
        }
        fragment_payload(
            Opcode::GridSnapshot.to_u16(),
            0,
            w.as_slice(),
            max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN),
            stream_id,
        )
    }

    /// Encode a `GRID_UPDATE` directly from pre-encoded `(row_index, row_bytes)` pairs into one or
    /// more bounded wire frames without cloning [`GridRow`] cell vectors.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_grid_update_preencoded_frames<S: AsRef<[u8]>>(
        terminal_ref: TerminalRef,
        base_seq: u64,
        frame_seq: u64,
        cols: u16,
        rows: u16,
        screen: ScreenKind,
        cursor: CursorState,
        modes: TerminalModes,
        title: Option<&str>,
        scrollback_lines: u32,
        dirty_rows: &[(u16, S)],
        max_frame_payload: u32,
        stream_id: u32,
    ) -> Result<Vec<Frame>, ProtocolError> {
        validate_grid_dims(cols, rows)?;
        if base_seq == 0 || frame_seq <= base_seq {
            return Err(ProtocolError::InvalidValue {
                field: "frame_seq",
                detail: format!(
                    "grid update requires 1 <= base_seq ({base_seq}) < frame_seq ({frame_seq})"
                ),
            });
        }
        if dirty_rows.len() > usize::from(rows) {
            return Err(ProtocolError::LimitExceeded {
                field: "dirty_rows",
                len: dirty_rows.len(),
                max: usize::from(rows),
            });
        }
        let rows_bytes: usize = dirty_rows.iter().map(|(_, r)| 2 + r.as_ref().len()).sum();
        let title_cap = title.map_or(0, str::len);
        let mut w = WireWriter::with_capacity(72 + title_cap + rows_bytes);
        terminal_ref.encode(&mut w);
        w.write_u64(base_seq);
        w.write_u64(frame_seq);
        w.write_u16(cols);
        w.write_u16(rows);
        w.write_u8(screen as u8);
        cursor.encode(&mut w);
        w.write_u32(modes.0);
        w.write_opt_str_u16("title", title, MAX_TITLE_LEN)?;
        w.write_u32(scrollback_lines);
        w.write_u16(dirty_rows.len() as u16);
        for (row_index, row_bytes) in dirty_rows {
            if *row_index >= rows {
                return Err(ProtocolError::InvalidValue {
                    field: "dirty_row.row_index",
                    detail: format!("row_index {} >= rows {}", row_index, rows),
                });
            }
            w.write_u16(*row_index);
            w.write_raw(row_bytes.as_ref());
        }
        fragment_payload(
            Opcode::GridUpdate.to_u16(),
            0,
            w.as_slice(),
            max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN),
            stream_id,
        )
    }

    /// Decode a reassembled message into `(request_id, Message)`.
    pub fn from_reassembled(msg: &ReassembledMessage) -> Result<(u32, Self), ProtocolError> {
        let opcode =
            Opcode::from_u16(msg.opcode).ok_or(ProtocolError::UnknownOpcode(msg.opcode))?;
        let decoded = Self::decode_payload(opcode, &msg.payload)?;
        Ok((msg.request_id, decoded))
    }
}

fn encode_spawn_params(
    w: &mut WireWriter,
    argv: &[String],
    cwd: Option<&str>,
    env: &[(String, String)],
) -> Result<(), ProtocolError> {
    if argv.len() > MAX_ARGV_COUNT {
        return Err(ProtocolError::LimitExceeded {
            field: "argv",
            len: argv.len(),
            max: MAX_ARGV_COUNT,
        });
    }
    w.write_u16(argv.len() as u16);
    for arg in argv {
        w.write_str_u16("argv[]", arg, MAX_ARG_STR_LEN)?;
    }
    w.write_opt_str_u16("cwd", cwd, MAX_ARG_STR_LEN)?;
    if env.len() > MAX_ENV_COUNT {
        return Err(ProtocolError::LimitExceeded {
            field: "env",
            len: env.len(),
            max: MAX_ENV_COUNT,
        });
    }
    w.write_u16(env.len() as u16);
    for (k, v) in env {
        w.write_str_u16("env.key", k, MAX_ARG_STR_LEN)?;
        w.write_str_u16("env.val", v, MAX_ARG_STR_LEN)?;
    }
    Ok(())
}

type SpawnParams = (Vec<String>, Option<String>, Vec<(String, String)>);

fn decode_spawn_params(r: &mut WireReader<'_>) -> Result<SpawnParams, ProtocolError> {
    let argc = usize::from(r.read_u16()?);
    if argc > MAX_ARGV_COUNT {
        return Err(ProtocolError::LimitExceeded {
            field: "argv",
            len: argc,
            max: MAX_ARGV_COUNT,
        });
    }
    let mut argv = Vec::with_capacity(argc);
    for _ in 0..argc {
        argv.push(r.read_str_u16("argv[]", MAX_ARG_STR_LEN)?);
    }
    let cwd = r.read_opt_str_u16("cwd", MAX_ARG_STR_LEN)?;
    let envc = usize::from(r.read_u16()?);
    if envc > MAX_ENV_COUNT {
        return Err(ProtocolError::LimitExceeded {
            field: "env",
            len: envc,
            max: MAX_ENV_COUNT,
        });
    }
    let mut env = Vec::with_capacity(envc);
    for _ in 0..envc {
        let k = r.read_str_u16("env.key", MAX_ARG_STR_LEN)?;
        let v = r.read_str_u16("env.val", MAX_ARG_STR_LEN)?;
        env.push((k, v));
    }
    Ok((argv, cwd, env))
}
