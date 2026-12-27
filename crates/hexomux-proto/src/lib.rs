//! HexoMux Wire Protocol v1 (`HMXP`).
//!
//! Pure-Rust, zero-dependency implementation of the versioned binary wire contract
//! shared by the HexoMux server, standalone visual viewer, mock server, and clients.

pub mod error;
pub mod frame;
pub mod message;
pub mod transport;
pub mod types;
pub mod wire;

pub use error::{ErrorCode, ProtocolError};
pub use frame::{
    fragment_payload, FragmentHeader, FragmentReassembler, Frame, FrameFlags, FrameHeader,
    ReassembledMessage, DEFAULT_MAX_FRAME_PAYLOAD_LEN, FRAGMENT_HEADER_LEN, FRAME_HEADER_LEN,
    MAX_FRAGMENT_COUNT, MAX_FRAME_PAYLOAD_LEN, MAX_INFLIGHT_FRAGMENT_STREAMS,
    MAX_REASSEMBLED_MESSAGE_LEN, MIN_FRAME_PAYLOAD_LEN, PROTOCOL_MAGIC, PROTOCOL_VERSION_V1,
};
pub use message::{Message, Opcode};
#[cfg(unix)]
pub use transport::{bind_unix_listener, connect_unix_stream};
pub use transport::{read_frame, write_frame, FramedConn};
pub use types::{
    validate_grid_dims, Capabilities, Cell, CellAttrs, CellContent, CellStyle, CellWidth,
    ClipboardTarget, Color, CursorShape, CursorState, DirtyRow, GridRow, Incarnation, KeyCode,
    KeyEventKind, LifecycleEvent, Modifiers, MouseButton, MouseEventKind, MouseTrackingMode,
    ProgressState, RowFlags, ScreenKind, ScrollbackAnchor, ScrollbackPageFlags, SignalKind,
    SubscribeFlags, SubscriptionPriority, TerminalDetails, TerminalEvent, TerminalId, TerminalInfo,
    TerminalModes, TerminalRef, TerminalState, WaitStatus, MAX_ARGV_COUNT, MAX_ARG_STR_LEN,
    MAX_COMM_LEN, MAX_ENV_COUNT, MAX_ERROR_MSG_LEN, MAX_GRAPHEME_BYTES, MAX_GRID_COLS,
    MAX_GRID_ROWS, MAX_HYPERLINK_URI_LEN, MAX_LABELS_COUNT, MAX_LABEL_KEY_LEN, MAX_LABEL_VAL_LEN,
    MAX_PASTE_LEN, MAX_PEER_NAME_LEN, MAX_SCROLLBACK_PAGE_ROWS, MAX_TERMINAL_LIST_LEN,
    MAX_TEXT_INPUT_LEN, MAX_TITLE_LEN,
};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
