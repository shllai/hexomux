use std::collections::BTreeMap;

use crate::error::ProtocolError;
use crate::wire::{WireReader, WireWriter};

/// Maximum grid width in columns.
pub const MAX_GRID_COLS: u16 = 1024;
/// Maximum grid height in rows.
pub const MAX_GRID_ROWS: u16 = 512;
/// Maximum UTF-8 byte length of a single cell grapheme cluster.
pub const MAX_GRAPHEME_BYTES: usize = 64;
/// Maximum byte length of an `INPUT_PASTE` or `ClipboardSet` payload (256 KiB).
pub const MAX_PASTE_LEN: usize = 256 * 1024;
/// Maximum byte length of `INPUT_TEXT` or `INPUT_RAW` (64 KiB).
pub const MAX_TEXT_INPUT_LEN: usize = 64 * 1024;
/// Maximum UTF-8 byte length of a terminal title.
pub const MAX_TITLE_LEN: usize = 512;
/// Maximum UTF-8 byte length of client/server diagnostic names.
pub const MAX_PEER_NAME_LEN: usize = 128;
/// Maximum UTF-8 byte length of error messages.
pub const MAX_ERROR_MSG_LEN: usize = 1024;
/// Maximum UTF-8 byte length of a hyperlink URI or parameter.
pub const MAX_HYPERLINK_URI_LEN: usize = 2048;
/// Maximum number of rows returned in one `SCROLLBACK_PAGE`.
pub const MAX_SCROLLBACK_PAGE_ROWS: u16 = 512;
/// Maximum number of argv strings in `TERMINAL_CREATE` / `TERMINAL_RESPAWN`.
pub const MAX_ARGV_COUNT: usize = 256;
/// Maximum length of a single argv/cwd/env string.
pub const MAX_ARG_STR_LEN: usize = 4096;
/// Maximum number of env pairs in `TERMINAL_CREATE` / `TERMINAL_RESPAWN`.
pub const MAX_ENV_COUNT: usize = 256;
/// Maximum number of terminals returned in one `TERMINAL_LIST_RESPONSE`.
pub const MAX_TERMINAL_LIST_LEN: usize = 4096;
/// Maximum number of labels stored on a single terminal.
pub const MAX_LABELS_COUNT: usize = 128;
/// Maximum UTF-8 byte length of a label key.
pub const MAX_LABEL_KEY_LEN: usize = 128;
/// Maximum UTF-8 byte length of a label value.
pub const MAX_LABEL_VAL_LEN: usize = 1024;
/// Maximum UTF-8 byte length of a process `comm` short name.
pub const MAX_COMM_LEN: usize = 256;

/// Opaque terminal identifier assigned by the server.
///
/// Clients MUST NOT infer ordering, layout, grouping, or reuse semantics from the raw integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TerminalId(pub u64);

/// Monotonically increasing lifecycle generation for a [`TerminalId`].
///
/// Incremented whenever a terminal is respawned, distinguishing frames and events of a previous
/// process from a newly spawned incarnation sharing the same `TerminalId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Incarnation(pub u64);

/// Versioned opaque handle identifying a specific terminal incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalRef {
    pub terminal_id: TerminalId,
    pub incarnation: Incarnation,
}

impl TerminalRef {
    pub const fn new(terminal_id: u64, incarnation: u64) -> Self {
        Self {
            terminal_id: TerminalId(terminal_id),
            incarnation: Incarnation(incarnation),
        }
    }

    pub(crate) fn encode(&self, w: &mut WireWriter) {
        w.write_u64(self.terminal_id.0);
        w.write_u64(self.incarnation.0);
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        let terminal_id = TerminalId(r.read_u64()?);
        let incarnation = Incarnation(r.read_u64()?);
        Ok(Self {
            terminal_id,
            incarnation,
        })
    }
}

/// 64-bit capability bitmask negotiated during `HELLO` / `WELCOME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities(pub u64);

impl Capabilities {
    pub const NONE: Self = Self(0);
    /// Multi-frame fragmentation and reassembly.
    pub const FRAGMENTATION: Self = Self(1 << 0);
    /// Paged scrollback history (`SCROLLBACK_GET` / `SCROLLBACK_PAGE`).
    pub const SCROLLBACK: Self = Self(1 << 1);
    /// Mouse mode reporting events and `INPUT_MOUSE`.
    pub const EVENTS_MOUSE: Self = Self(1 << 2);
    /// Focus reporting events and `INPUT_FOCUS`.
    pub const EVENTS_FOCUS: Self = Self(1 << 3);
    /// OSC 8 hyperlink definitions and `hyperlink_id` cell references.
    pub const EVENTS_HYPERLINKS: Self = Self(1 << 4);
    /// OSC 52 clipboard events.
    pub const EVENTS_CLIPBOARD: Self = Self(1 << 5);
    /// BEL notification events.
    pub const EVENTS_BELL: Self = Self(1 << 6);
    /// OSC 9;4 progress indicator events.
    pub const EVENTS_PROGRESS: Self = Self(1 << 7);
    /// Extended keyboard protocol hints (Kitty keyboard protocol).
    pub const KITTY_KEYBOARD: Self = Self(1 << 8);
    /// DEC mode 2026 synchronized output hints.
    pub const SYNCHRONIZED_OUTPUT: Self = Self(1 << 9);
    /// Per-subscription priority & FPS pacing (`SET_PRIORITY`).
    pub const PRIORITY_SCHEDULING: Self = Self(1 << 10);
    /// Distinct `TerminalState::Restorable` (`tag = 2`) for manifest-reloaded terminals.
    pub const RESTORABLE_STATE: Self = Self(1 << 11);
    /// Live terminal metadata (`TERMINAL_DESCRIBE`, `TERMINAL_SET_LABELS`).
    pub const TERMINAL_METADATA: Self = Self(1 << 12);
    /// Explicit interactive ownership takeover (`SubscribeFlags::TAKE_OWNERSHIP`, `OwnershipChanged`).
    pub const OWNERSHIP_TAKEOVER: Self = Self(1 << 13);
    /// Global daemon lifecycle push stream (`SUBSCRIBE_LIFECYCLE`, `UNSUBSCRIBE_LIFECYCLE`, `LIFECYCLE_EVENT`).
    pub const LIFECYCLE_EVENTS: Self = Self(1 << 14);

    /// Original baseline Protocol v1 capabilities (bits `0..=10`), before SHL-103 extensions.
    pub const V1_BASE: Self = Self(
        Self::FRAGMENTATION.0
            | Self::SCROLLBACK.0
            | Self::EVENTS_MOUSE.0
            | Self::EVENTS_FOCUS.0
            | Self::EVENTS_HYPERLINKS.0
            | Self::EVENTS_CLIPBOARD.0
            | Self::EVENTS_BELL.0
            | Self::EVENTS_PROGRESS.0
            | Self::KITTY_KEYBOARD.0
            | Self::SYNCHRONIZED_OUTPUT.0
            | Self::PRIORITY_SCHEDULING.0,
    );

    /// All capabilities defined in Wire Protocol v1.
    pub const ALL_V1: Self = Self(
        Self::V1_BASE.0
            | Self::RESTORABLE_STATE.0
            | Self::TERMINAL_METADATA.0
            | Self::OWNERSHIP_TAKEOVER.0
            | Self::LIFECYCLE_EVENTS.0,
    );

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn contains(self, required: Self) -> bool {
        (self.0 & required.0) == required.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Lifecycle state of a terminal instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalState {
    Running,
    Exited {
        exit_code: Option<i32>,
        signal: Option<u32>,
    },
    /// Loaded from durable manifest on daemon restart and awaiting explicit `TERMINAL_RESPAWN`
    /// (never auto-launched on boot). Capability-gated by `CAP_RESTORABLE_STATE` (`tag = 2`).
    Restorable,
}

impl TerminalState {
    /// Downgrade `TerminalState::Restorable` to `Exited { exit_code: None, signal: None }` when
    /// sending to a legacy client that did not negotiate `CAP_RESTORABLE_STATE`.
    pub const fn downgrade_for_caps(self, negotiated_caps: Capabilities) -> Self {
        if matches!(self, Self::Restorable)
            && !negotiated_caps.contains(Capabilities::RESTORABLE_STATE)
        {
            Self::Exited {
                exit_code: None,
                signal: None,
            }
        } else {
            self
        }
    }

    pub(crate) fn encode(&self, w: &mut WireWriter) {
        match *self {
            Self::Running => w.write_u8(0),
            Self::Exited { exit_code, signal } => {
                w.write_u8(1);
                match exit_code {
                    Some(c) => {
                        w.write_bool(true);
                        w.write_i32(c);
                    }
                    None => w.write_bool(false),
                }
                match signal {
                    Some(s) => {
                        w.write_bool(true);
                        w.write_u32(s);
                    }
                    None => w.write_bool(false),
                }
            }
            Self::Restorable => w.write_u8(2),
        }
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            0 => Ok(Self::Running),
            1 => {
                let exit_code = if r.read_bool("exit_code_present")? {
                    Some(r.read_i32()?)
                } else {
                    None
                };
                let signal = if r.read_bool("signal_present")? {
                    Some(r.read_u32()?)
                } else {
                    None
                };
                Ok(Self::Exited { exit_code, signal })
            }
            2 => Ok(Self::Restorable),
            other => Err(ProtocolError::InvalidValue {
                field: "terminal_state",
                detail: format!("unknown tag {other}"),
            }),
        }
    }
}

/// Summary metadata for a terminal instance (no session/window/pane/tab concepts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalInfo {
    pub terminal_ref: TerminalRef,
    pub cols: u16,
    pub rows: u16,
    pub state: TerminalState,
    pub title: String,
    pub created_at_ms: u64,
}

impl TerminalInfo {
    /// Downgrade capability-gated fields (such as `TerminalState::Restorable`) for clients that
    /// did not negotiate the corresponding capability bit.
    pub fn downgrade_for_caps(&mut self, negotiated_caps: Capabilities) {
        self.state = self.state.downgrade_for_caps(negotiated_caps);
    }
    pub(crate) fn encode(&self, w: &mut WireWriter) -> Result<(), ProtocolError> {
        validate_grid_dims(self.cols, self.rows)?;
        self.terminal_ref.encode(w);
        w.write_u16(self.cols);
        w.write_u16(self.rows);
        self.state.encode(w);
        w.write_str_u16("title", &self.title, MAX_TITLE_LEN)?;
        w.write_u64(self.created_at_ms);
        Ok(())
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        let terminal_ref = TerminalRef::decode(r)?;
        let cols = r.read_u16()?;
        let rows = r.read_u16()?;
        validate_grid_dims(cols, rows)?;
        let state = TerminalState::decode(r)?;
        let title = r.read_str_u16("title", MAX_TITLE_LEN)?;
        let created_at_ms = r.read_u64()?;
        Ok(Self {
            terminal_ref,
            cols,
            rows,
            state,
            title,
            created_at_ms,
        })
    }
}

/// POSIX signal specifier for `TERMINAL_SIGNAL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    SigInt,
    SigTerm,
    SigKill,
    SigHup,
    SigQuit,
    SigStop,
    SigCont,
    SigUsr1,
    SigUsr2,
    Raw(u32),
}

impl SignalKind {
    pub(crate) fn encode(&self, w: &mut WireWriter) {
        match *self {
            Self::SigInt => w.write_u8(1),
            Self::SigTerm => w.write_u8(2),
            Self::SigKill => w.write_u8(3),
            Self::SigHup => w.write_u8(4),
            Self::SigQuit => w.write_u8(5),
            Self::SigStop => w.write_u8(6),
            Self::SigCont => w.write_u8(7),
            Self::SigUsr1 => w.write_u8(8),
            Self::SigUsr2 => w.write_u8(9),
            Self::Raw(num) => {
                w.write_u8(255);
                w.write_u32(num);
            }
        }
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            1 => Ok(Self::SigInt),
            2 => Ok(Self::SigTerm),
            3 => Ok(Self::SigKill),
            4 => Ok(Self::SigHup),
            5 => Ok(Self::SigQuit),
            6 => Ok(Self::SigStop),
            7 => Ok(Self::SigCont),
            8 => Ok(Self::SigUsr1),
            9 => Ok(Self::SigUsr2),
            255 => Ok(Self::Raw(r.read_u32()?)),
            other => Err(ProtocolError::InvalidValue {
                field: "signal",
                detail: format!("unknown signal tag {other}"),
            }),
        }
    }
}

/// Outcome returned by `TERMINAL_WAIT_RESPONSE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitStatus {
    Running,
    Exited {
        exit_code: Option<i32>,
        signal: Option<u32>,
    },
    TimedOut,
}

impl WaitStatus {
    pub(crate) fn encode(&self, w: &mut WireWriter) {
        match *self {
            Self::Running => w.write_u8(0),
            Self::Exited { exit_code, signal } => {
                w.write_u8(1);
                match exit_code {
                    Some(c) => {
                        w.write_bool(true);
                        w.write_i32(c);
                    }
                    None => w.write_bool(false),
                }
                match signal {
                    Some(s) => {
                        w.write_bool(true);
                        w.write_u32(s);
                    }
                    None => w.write_bool(false),
                }
            }
            Self::TimedOut => w.write_u8(2),
        }
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            0 => Ok(Self::Running),
            1 => {
                let exit_code = if r.read_bool("exit_code_present")? {
                    Some(r.read_i32()?)
                } else {
                    None
                };
                let signal = if r.read_bool("signal_present")? {
                    Some(r.read_u32()?)
                } else {
                    None
                };
                Ok(Self::Exited { exit_code, signal })
            }
            2 => Ok(Self::TimedOut),
            other => Err(ProtocolError::InvalidValue {
                field: "wait_status",
                detail: format!("unknown tag {other}"),
            }),
        }
    }
}

/// Scheduling priority for a terminal subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum SubscriptionPriority {
    /// Focused / foreground interactive terminal.
    High = 0,
    /// Standard active visible terminal.
    Normal = 1,
    /// Background or thumbnail terminal.
    Low = 2,
    /// Frame streaming paused (retains subscription; resume triggers resync/snapshot).
    Paused = 3,
}

impl SubscriptionPriority {
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::High),
            1 => Ok(Self::Normal),
            2 => Ok(Self::Low),
            3 => Ok(Self::Paused),
            other => Err(ProtocolError::InvalidValue {
                field: "priority",
                detail: format!("unknown priority {other}"),
            }),
        }
    }
}

/// Bitflags on `SUBSCRIBE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubscribeFlags(pub u16);

impl SubscribeFlags {
    pub const NONE: Self = Self(0);
    /// Request an immediate full `GRID_SNAPSHOT` upon subscribing.
    pub const REQUEST_INITIAL_SNAPSHOT: u16 = 0x0001;
    /// Deliver capability-gated `TERMINAL_EVENT` messages for this terminal.
    pub const INCLUDE_EVENTS: u16 = 0x0002;
    /// Subscribe strictly as a read-only observer (never acquires interactive ownership or resizes).
    pub const READ_ONLY: u16 = 0x0004;
    /// Explicitly claim interactive ownership from any currently attached owner (requires
    /// `CAP_OWNERSHIP_TAKEOVER`, `priority = High`, and `!READ_ONLY`).
    pub const TAKE_OWNERSHIP: u16 = 0x0008;
    const KNOWN_MASK: u16 = Self::REQUEST_INITIAL_SNAPSHOT
        | Self::INCLUDE_EVENTS
        | Self::READ_ONLY
        | Self::TAKE_OWNERSHIP;

    pub const fn requests_snapshot(self) -> bool {
        (self.0 & Self::REQUEST_INITIAL_SNAPSHOT) != 0
    }

    pub const fn includes_events(self) -> bool {
        (self.0 & Self::INCLUDE_EVENTS) != 0
    }

    pub const fn is_read_only(self) -> bool {
        (self.0 & Self::READ_ONLY) != 0
    }

    pub const fn takes_ownership(self) -> bool {
        (self.0 & Self::TAKE_OWNERSHIP) != 0
    }

    pub fn validate(self) -> Result<(), ProtocolError> {
        if (self.0 & !Self::KNOWN_MASK) != 0 {
            return Err(ProtocolError::InvalidValue {
                field: "subscribe_flags",
                detail: format!("unknown flags 0x{:04x}", self.0),
            });
        }
        Ok(())
    }
}

/// Active screen buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScreenKind {
    Normal = 0,
    Alternate = 1,
}

impl ScreenKind {
    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::Normal),
            1 => Ok(Self::Alternate),
            other => Err(ProtocolError::InvalidValue {
                field: "screen_kind",
                detail: format!("unknown screen kind {other}"),
            }),
        }
    }
}

/// Cursor visual shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CursorShape {
    Block = 0,
    Underline = 1,
    Bar = 2,
    HollowBlock = 3,
}

impl CursorShape {
    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::Block),
            1 => Ok(Self::Underline),
            2 => Ok(Self::Bar),
            3 => Ok(Self::HollowBlock),
            other => Err(ProtocolError::InvalidValue {
                field: "cursor_shape",
                detail: format!("unknown cursor shape {other}"),
            }),
        }
    }
}

/// Cursor position and presentation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState {
    pub col: u16,
    pub row: u16,
    pub visible: bool,
    pub shape: CursorShape,
    pub blinking: bool,
}

impl CursorState {
    pub(crate) fn encode(&self, w: &mut WireWriter) {
        w.write_u16(self.col);
        w.write_u16(self.row);
        w.write_bool(self.visible);
        w.write_u8(self.shape as u8);
        w.write_bool(self.blinking);
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        let col = r.read_u16()?;
        let row = r.read_u16()?;
        let visible = r.read_bool("cursor.visible")?;
        let shape = CursorShape::from_u8(r.read_u8()?)?;
        let blinking = r.read_bool("cursor.blinking")?;
        Ok(Self {
            col,
            row,
            visible,
            shape,
            blinking,
        })
    }
}

/// Active terminal mode bitmask carried in grid frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalModes(pub u32);

impl TerminalModes {
    pub const NONE: Self = Self(0);
    pub const AUTO_WRAP: u32 = 1 << 0;
    pub const ORIGIN_MODE: u32 = 1 << 1;
    pub const APPLICATION_CURSOR_KEYS: u32 = 1 << 2;
    pub const APPLICATION_KEYPAD: u32 = 1 << 3;
    pub const BRACKETED_PASTE: u32 = 1 << 4;
    pub const FOCUS_REPORTING: u32 = 1 << 5;
    pub const MOUSE_X10: u32 = 1 << 6;
    pub const MOUSE_BUTTON_EVENT: u32 = 1 << 7;
    pub const MOUSE_ANY_EVENT: u32 = 1 << 8;
    pub const MOUSE_SGR_EXT: u32 = 1 << 9;
    pub const ALT_SCREEN: u32 = 1 << 10;
    pub const SYNCHRONIZED_OUTPUT: u32 = 1 << 11;
    pub const REVERSE_VIDEO: u32 = 1 << 12;
    pub const INSERT_MODE: u32 = 1 << 13;
    pub const LINEFEED_NEWLINE: u32 = 1 << 14;
    pub const KITTY_KEYBOARD_ACTIVE: u32 = 1 << 15;
}

/// Terminal cell color value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    /// 256-color palette index (0..15 ANSI, 16..231 6x6x6 cube, 232..255 grayscale).
    Indexed(u8),
    /// 24-bit sRGB truecolor.
    Rgb(u8, u8, u8),
}

impl Color {
    pub(crate) fn encode(&self, w: &mut WireWriter) {
        match *self {
            Self::Default => w.write_u8(0),
            Self::Indexed(idx) => {
                w.write_u8(1);
                w.write_u8(idx);
            }
            Self::Rgb(r, g, b) => {
                w.write_u8(2);
                w.write_u8(r);
                w.write_u8(g);
                w.write_u8(b);
            }
        }
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            0 => Ok(Self::Default),
            1 => Ok(Self::Indexed(r.read_u8()?)),
            2 => {
                let red = r.read_u8()?;
                let green = r.read_u8()?;
                let blue = r.read_u8()?;
                Ok(Self::Rgb(red, green, blue))
            }
            other => Err(ProtocolError::InvalidValue {
                field: "color",
                detail: format!("unknown color tag {other}"),
            }),
        }
    }
}

/// Cell SGR text attribute bitflags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellAttrs(pub u16);

impl CellAttrs {
    pub const NONE: Self = Self(0);
    pub const BOLD: u16 = 1 << 0;
    pub const FAINT: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const UNDERLINE_SINGLE: u16 = 1 << 3;
    pub const UNDERLINE_DOUBLE: u16 = 1 << 4;
    pub const UNDERLINE_CURLY: u16 = 1 << 5;
    pub const UNDERLINE_DOTTED: u16 = 1 << 6;
    pub const UNDERLINE_DASHED: u16 = 1 << 7;
    pub const BLINK: u16 = 1 << 8;
    pub const INVERSE: u16 = 1 << 9;
    pub const INVISIBLE: u16 = 1 << 10;
    pub const STRIKETHROUGH: u16 = 1 << 11;
    pub const OVERLINE: u16 = 1 << 12;
    /// Internal wire indicator: `hyperlink_id` is non-zero and follows style fields.
    pub(crate) const WIRE_HAS_HYPERLINK: u16 = 1 << 13;
    /// Internal wire indicator: `underline_color` is non-default and follows style fields.
    pub(crate) const WIRE_HAS_UNDERLINE_COLOR: u16 = 1 << 14;

    const PUBLIC_MASK: u16 = (1 << 13) - 1;

    pub const fn without_wire_bits(self) -> Self {
        Self(self.0 & Self::PUBLIC_MASK)
    }
}

/// Visual styling of a terminal grid cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellStyle {
    pub fg: Color,
    pub bg: Color,
    pub underline_color: Color,
    pub attrs: CellAttrs,
    /// Optional OSC 8 hyperlink ID (`0` = none).
    pub hyperlink_id: u32,
}

impl CellStyle {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn encode(&self, w: &mut WireWriter) {
        self.fg.encode(w);
        self.bg.encode(w);
        let mut wire_attrs = self.attrs.without_wire_bits().0;
        let has_ul_color = self.underline_color != Color::Default;
        let has_link = self.hyperlink_id != 0;
        if has_ul_color {
            wire_attrs |= CellAttrs::WIRE_HAS_UNDERLINE_COLOR;
        }
        if has_link {
            wire_attrs |= CellAttrs::WIRE_HAS_HYPERLINK;
        }
        w.write_u16(wire_attrs);
        if has_ul_color {
            self.underline_color.encode(w);
        }
        if has_link {
            w.write_u32(self.hyperlink_id);
        }
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        let fg = Color::decode(r)?;
        let bg = Color::decode(r)?;
        let raw_attrs = r.read_u16()?;
        if (raw_attrs & (1 << 15)) != 0 {
            return Err(ProtocolError::InvalidValue {
                field: "cell_attrs",
                detail: format!("reserved bit 15 set in attrs 0x{raw_attrs:04x}"),
            });
        }
        let has_ul_color = (raw_attrs & CellAttrs::WIRE_HAS_UNDERLINE_COLOR) != 0;
        let has_link = (raw_attrs & CellAttrs::WIRE_HAS_HYPERLINK) != 0;
        let underline_color = if has_ul_color {
            Color::decode(r)?
        } else {
            Color::Default
        };
        let hyperlink_id = if has_link { r.read_u32()? } else { 0 };
        Ok(Self {
            fg,
            bg,
            underline_color,
            attrs: CellAttrs(raw_attrs).without_wire_bits(),
            hyperlink_id,
        })
    }
}

/// Cell width and wide-character continuation classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum CellWidth {
    /// Standard 1-column cell.
    #[default]
    Normal = 0,
    /// Lead cell of a 2-column wide character (CJK, emoji).
    Wide = 1,
    /// Trailing continuation spacer immediately following a `Wide` cell.
    SpacerTail = 2,
    /// End-of-row wrap spacer emitted when a wide character wraps to the next line.
    SpacerHead = 3,
}

impl CellWidth {
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::Normal,
            1 => Self::Wide,
            2 => Self::SpacerTail,
            _ => Self::SpacerHead,
        }
    }
}

/// Character or grapheme cluster content of a single cell.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CellContent {
    /// Blank cell (renders as background space).
    #[default]
    Empty,
    /// Single Unicode scalar value.
    Char(char),
    /// Multi-codepoint UTF-8 grapheme cluster (e.g. ZWJ emoji, combining marks, flags).
    Grapheme(String),
}

/// A single terminal grid cell.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Cell {
    pub content: CellContent,
    pub width: CellWidth,
    pub style: CellStyle,
}

impl Cell {
    pub fn blank() -> Self {
        Self::default()
    }

    pub fn ascii(ch: char, style: CellStyle) -> Self {
        Self {
            content: CellContent::Char(ch),
            width: CellWidth::Normal,
            style,
        }
    }

    pub fn wide(ch: char, style: CellStyle) -> Self {
        Self {
            content: CellContent::Char(ch),
            width: CellWidth::Wide,
            style,
        }
    }

    pub fn spacer_tail(style: CellStyle) -> Self {
        Self {
            content: CellContent::Empty,
            width: CellWidth::SpacerTail,
            style,
        }
    }

    pub fn spacer_head(style: CellStyle) -> Self {
        Self {
            content: CellContent::Empty,
            width: CellWidth::SpacerHead,
            style,
        }
    }

    pub fn grapheme(s: impl Into<String>, width: CellWidth, style: CellStyle) -> Self {
        Self {
            content: CellContent::Grapheme(s.into()),
            width,
            style,
        }
    }
}

/// Per-row presentation and line-wrapping flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RowFlags(pub u8);

impl RowFlags {
    pub const NONE: Self = Self(0);
    /// Row soft-wraps onto the following row.
    pub const WRAPPED: u8 = 1 << 0;
    /// DEC double-width line (DECDWL).
    pub const DOUBLE_WIDTH: u8 = 1 << 1;
    /// DEC double-height top half (DECDHL).
    pub const DOUBLE_HEIGHT_TOP: u8 = 1 << 2;
    /// DEC double-height bottom half (DECDHL).
    pub const DOUBLE_HEIGHT_BOTTOM: u8 = 1 << 3;

    const KNOWN_MASK: u8 =
        Self::WRAPPED | Self::DOUBLE_WIDTH | Self::DOUBLE_HEIGHT_TOP | Self::DOUBLE_HEIGHT_BOTTOM;

    pub const fn is_wrapped(self) -> bool {
        (self.0 & Self::WRAPPED) != 0
    }

    pub fn validate(self) -> Result<(), ProtocolError> {
        if (self.0 & !Self::KNOWN_MASK) != 0 {
            return Err(ProtocolError::InvalidValue {
                field: "row_flags",
                detail: format!("unknown row flags 0x{:02x}", self.0),
            });
        }
        Ok(())
    }
}

/// A full row of terminal cells with deterministic RLE + style-reuse wire encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridRow {
    pub flags: RowFlags,
    pub cells: Vec<Cell>,
}

impl GridRow {
    pub fn blank(cols: u16) -> Self {
        Self {
            flags: RowFlags::NONE,
            cells: vec![Cell::blank(); usize::from(cols)],
        }
    }

    /// Encode this row's canonical Protocol v1 wire representation (RLE + style reuse) into a
    /// standalone byte vector suitable for zero-copy caching across subscribers.
    pub fn encode_wire_bytes(&self, expected_cols: u16) -> Result<Vec<u8>, ProtocolError> {
        let mut w = WireWriter::with_capacity(usize::from(expected_cols) * 2 + 8);
        self.encode(expected_cols, &mut w)?;
        Ok(w.into_bytes())
    }

    /// Decode a standalone Protocol v1 wire-encoded row produced by [`Self::encode_wire_bytes`].
    pub fn decode_wire_bytes(expected_cols: u16, bytes: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = WireReader::new(bytes);
        let row = Self::decode(expected_cols, &mut r)?;
        r.finish()?;
        Ok(row)
    }

    pub(crate) fn encode(
        &self,
        expected_cols: u16,
        w: &mut WireWriter,
    ) -> Result<(), ProtocolError> {
        self.flags.validate()?;
        if self.cells.len() != usize::from(expected_cols) {
            return Err(ProtocolError::InvalidValue {
                field: "grid_row.cells",
                detail: format!(
                    "row has {} cells, expected {expected_cols}",
                    self.cells.len()
                ),
            });
        }
        w.write_u8(self.flags.0);
        let count_offset = w.len();
        w.write_u16(0);

        let mut entry_count: usize = 0;
        let mut prev_style: Option<CellStyle> = None;
        let mut idx = 0usize;
        let total = self.cells.len();

        while idx < total {
            let cell = &self.cells[idx];
            let mut repeat: u16 = 1;
            while idx + usize::from(repeat) < total
                && repeat < u16::MAX
                && self.cells[idx + usize::from(repeat)] == *cell
            {
                repeat += 1;
            }
            idx += usize::from(repeat);
            entry_count += 1;

            let content_kind: u8 = match &cell.content {
                CellContent::Empty => 0,
                CellContent::Char(ch) if (*ch as u32) < 0x80 => 1,
                CellContent::Char(_) => 2,
                CellContent::Grapheme(g) => {
                    if g.is_empty() || g.len() > MAX_GRAPHEME_BYTES {
                        return Err(ProtocolError::LimitExceeded {
                            field: "cell.grapheme",
                            len: g.len(),
                            max: MAX_GRAPHEME_BYTES,
                        });
                    }
                    3
                }
            };
            let reuse_prev = prev_style.is_some_and(|ps| ps == cell.style);
            let is_default = !reuse_prev && cell.style.is_default();
            let has_repeat = repeat > 1;

            let mut hdr = (cell.width as u8) & 0x03;
            hdr |= (content_kind & 0x03) << 2;
            if reuse_prev {
                hdr |= 1 << 4;
            }
            if is_default {
                hdr |= 1 << 5;
            }
            if has_repeat {
                hdr |= 1 << 6;
            }
            w.write_u8(hdr);

            if has_repeat {
                w.write_u16(repeat);
            }
            if !reuse_prev && !is_default {
                cell.style.encode(w);
            }
            prev_style = Some(cell.style);

            match &cell.content {
                CellContent::Empty => {}
                CellContent::Char(ch) if (*ch as u32) < 0x80 => {
                    w.write_u8(*ch as u8);
                }
                CellContent::Char(ch) => {
                    w.write_u32(*ch as u32);
                }
                CellContent::Grapheme(g) => {
                    w.write_u8(g.len() as u8);
                    w.write_raw(g.as_bytes());
                }
            }
        }

        let entry_count_u16 =
            u16::try_from(entry_count).map_err(|_| ProtocolError::LimitExceeded {
                field: "grid_row.runs",
                len: entry_count,
                max: usize::from(u16::MAX),
            })?;
        w.patch_u16(count_offset, entry_count_u16);
        Ok(())
    }

    pub(crate) fn decode(
        expected_cols: u16,
        r: &mut WireReader<'_>,
    ) -> Result<Self, ProtocolError> {
        let flags = RowFlags(r.read_u8()?);
        flags.validate()?;
        let entry_count = r.read_u16()?;
        let target = usize::from(expected_cols);
        let mut cells = Vec::with_capacity(target);
        let mut prev_style: Option<CellStyle> = None;

        for idx in 0..entry_count {
            let hdr = r.read_u8()?;
            if (hdr & 0x80) != 0 {
                return Err(ProtocolError::InvalidValue {
                    field: "cell_header",
                    detail: format!("reserved bit 7 set in 0x{hdr:02x}"),
                });
            }
            let width = CellWidth::from_bits(hdr & 0x03);
            let content_kind = (hdr >> 2) & 0x03;
            let reuse_prev = (hdr & (1 << 4)) != 0;
            let default_style = (hdr & (1 << 5)) != 0;
            let has_repeat = (hdr & (1 << 6)) != 0;

            if reuse_prev && default_style {
                return Err(ProtocolError::InvalidValue {
                    field: "cell_header",
                    detail: "reuse_prev_style and default_style cannot both be set".into(),
                });
            }
            let repeat = if has_repeat {
                let rep = r.read_u16()?;
                if rep == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "cell.repeat",
                        detail: "repeat count must be >= 1".into(),
                    });
                }
                usize::from(rep)
            } else {
                1
            };

            if cells.len().saturating_add(repeat) > target {
                return Err(ProtocolError::InvalidValue {
                    field: "grid_row.cells",
                    detail: format!(
                        "decoded cells ({}) exceed row width ({target})",
                        cells.len().saturating_add(repeat)
                    ),
                });
            }

            let style = if reuse_prev {
                prev_style.ok_or_else(|| ProtocolError::InvalidValue {
                    field: "cell_header",
                    detail: format!("reuse_prev_style set on first run (idx {idx})"),
                })?
            } else if default_style {
                CellStyle::default()
            } else {
                CellStyle::decode(r)?
            };
            prev_style = Some(style);

            let content = match content_kind {
                0 => CellContent::Empty,
                1 => {
                    let b = r.read_u8()?;
                    if b >= 0x80 {
                        return Err(ProtocolError::InvalidValue {
                            field: "cell.ascii",
                            detail: format!("non-ASCII byte 0x{b:02x}"),
                        });
                    }
                    CellContent::Char(char::from(b))
                }
                2 => {
                    let scalar = r.read_u32()?;
                    let ch = char::from_u32(scalar).ok_or_else(|| ProtocolError::InvalidValue {
                        field: "cell.char",
                        detail: format!("invalid Unicode scalar 0x{scalar:x}"),
                    })?;
                    CellContent::Char(ch)
                }
                3 => {
                    let len = usize::from(r.read_u8()?);
                    if len == 0 || len > MAX_GRAPHEME_BYTES {
                        return Err(ProtocolError::LimitExceeded {
                            field: "cell.grapheme",
                            len,
                            max: MAX_GRAPHEME_BYTES,
                        });
                    }
                    let slice = r.read_exact(len)?;
                    let s = std::str::from_utf8(slice)
                        .map(ToOwned::to_owned)
                        .map_err(|_| ProtocolError::InvalidUtf8)?;
                    CellContent::Grapheme(s)
                }
                _ => unreachable!(),
            };

            let cell = Cell {
                content,
                width,
                style,
            };
            for _ in 0..repeat {
                cells.push(cell.clone());
            }
        }

        if cells.len() != target {
            return Err(ProtocolError::InvalidValue {
                field: "grid_row.cells",
                detail: format!("decoded {} cells, expected {target}", cells.len()),
            });
        }

        Ok(Self { flags, cells })
    }
}

/// A dirty row entry inside `GRID_UPDATE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyRow {
    pub row_index: u16,
    pub row: GridRow,
}

/// Logical key codes for `INPUT_KEY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    /// Function keys F1..=F35.
    F(u8),
    Null,
}

impl KeyCode {
    pub(crate) fn encode(&self, w: &mut WireWriter) -> Result<(), ProtocolError> {
        match *self {
            Self::Char(c) => {
                w.write_u8(1);
                w.write_u32(c as u32);
            }
            Self::Enter => w.write_u8(2),
            Self::Tab => w.write_u8(3),
            Self::Backspace => w.write_u8(4),
            Self::Escape => w.write_u8(5),
            Self::Up => w.write_u8(6),
            Self::Down => w.write_u8(7),
            Self::Left => w.write_u8(8),
            Self::Right => w.write_u8(9),
            Self::Home => w.write_u8(10),
            Self::End => w.write_u8(11),
            Self::PageUp => w.write_u8(12),
            Self::PageDown => w.write_u8(13),
            Self::Insert => w.write_u8(14),
            Self::Delete => w.write_u8(15),
            Self::F(n) => {
                if n == 0 || n > 35 {
                    return Err(ProtocolError::InvalidValue {
                        field: "key.f",
                        detail: format!("function key F{n} out of range 1..=35"),
                    });
                }
                w.write_u8(16);
                w.write_u8(n);
            }
            Self::Null => w.write_u8(17),
        }
        Ok(())
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            1 => {
                let scalar = r.read_u32()?;
                let ch = char::from_u32(scalar).ok_or_else(|| ProtocolError::InvalidValue {
                    field: "key.char",
                    detail: format!("invalid Unicode scalar 0x{scalar:x}"),
                })?;
                Ok(Self::Char(ch))
            }
            2 => Ok(Self::Enter),
            3 => Ok(Self::Tab),
            4 => Ok(Self::Backspace),
            5 => Ok(Self::Escape),
            6 => Ok(Self::Up),
            7 => Ok(Self::Down),
            8 => Ok(Self::Left),
            9 => Ok(Self::Right),
            10 => Ok(Self::Home),
            11 => Ok(Self::End),
            12 => Ok(Self::PageUp),
            13 => Ok(Self::PageDown),
            14 => Ok(Self::Insert),
            15 => Ok(Self::Delete),
            16 => {
                let n = r.read_u8()?;
                if n == 0 || n > 35 {
                    return Err(ProtocolError::InvalidValue {
                        field: "key.f",
                        detail: format!("function key F{n} out of range 1..=35"),
                    });
                }
                Ok(Self::F(n))
            }
            17 => Ok(Self::Null),
            other => Err(ProtocolError::InvalidValue {
                field: "key_code",
                detail: format!("unknown key code tag {other}"),
            }),
        }
    }
}

/// Keyboard and pointer modifier bitflags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers(pub u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const SHIFT: u8 = 1 << 0;
    pub const ALT: u8 = 1 << 1;
    pub const CTRL: u8 = 1 << 2;
    pub const SUPER: u8 = 1 << 3;
    pub const META: u8 = 1 << 4;
    pub const CAPS_LOCK: u8 = 1 << 5;
    pub const NUM_LOCK: u8 = 1 << 6;
    const KNOWN_MASK: u8 = (1 << 7) - 1;

    pub fn validate(self) -> Result<(), ProtocolError> {
        if (self.0 & !Self::KNOWN_MASK) != 0 {
            return Err(ProtocolError::InvalidValue {
                field: "modifiers",
                detail: format!("unknown modifier bit in 0x{:02x}", self.0),
            });
        }
        Ok(())
    }
}

/// Key transition type for `INPUT_KEY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyEventKind {
    Press = 0,
    Repeat = 1,
    Release = 2,
}

impl KeyEventKind {
    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::Press),
            1 => Ok(Self::Repeat),
            2 => Ok(Self::Release),
            other => Err(ProtocolError::InvalidValue {
                field: "key_event_kind",
                detail: format!("unknown kind {other}"),
            }),
        }
    }
}

/// Clipboard selection target for OSC 52 events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ClipboardTarget {
    Clipboard = 0,
    Primary = 1,
    Secondary = 2,
}

impl ClipboardTarget {
    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::Clipboard),
            1 => Ok(Self::Primary),
            2 => Ok(Self::Secondary),
            other => Err(ProtocolError::InvalidValue {
                field: "clipboard_target",
                detail: format!("unknown target {other}"),
            }),
        }
    }
}

/// OSC 9;4 progress indicator state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ProgressState {
    Hidden = 0,
    Normal = 1,
    Error = 2,
    Indeterminate = 3,
    Paused = 4,
}

impl ProgressState {
    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::Hidden),
            1 => Ok(Self::Normal),
            2 => Ok(Self::Error),
            3 => Ok(Self::Indeterminate),
            4 => Ok(Self::Paused),
            other => Err(ProtocolError::InvalidValue {
                field: "progress_state",
                detail: format!("unknown state {other}"),
            }),
        }
    }
}

/// Mouse reporting mode reported by a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseTrackingMode {
    Off = 0,
    X10 = 1,
    ButtonEvent = 2,
    AnyEvent = 3,
}

impl MouseTrackingMode {
    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::Off),
            1 => Ok(Self::X10),
            2 => Ok(Self::ButtonEvent),
            3 => Ok(Self::AnyEvent),
            other => Err(ProtocolError::InvalidValue {
                field: "mouse_tracking_mode",
                detail: format!("unknown mode {other}"),
            }),
        }
    }
}

/// Mouse input event kind for `INPUT_MOUSE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseEventKind {
    Press = 0,
    Release = 1,
    Move = 2,
    ScrollUp = 3,
    ScrollDown = 4,
    ScrollLeft = 5,
    ScrollRight = 6,
}

impl MouseEventKind {
    pub fn from_u8(raw: u8) -> Result<Self, ProtocolError> {
        match raw {
            0 => Ok(Self::Press),
            1 => Ok(Self::Release),
            2 => Ok(Self::Move),
            3 => Ok(Self::ScrollUp),
            4 => Ok(Self::ScrollDown),
            5 => Ok(Self::ScrollLeft),
            6 => Ok(Self::ScrollRight),
            other => Err(ProtocolError::InvalidValue {
                field: "mouse_event_kind",
                detail: format!("unknown kind {other}"),
            }),
        }
    }
}

/// Mouse button identifier for `INPUT_MOUSE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    None,
    Left,
    Middle,
    Right,
    Extra(u8),
}

impl MouseButton {
    pub(crate) fn encode(&self, w: &mut WireWriter) {
        match *self {
            Self::None => w.write_u8(0),
            Self::Left => w.write_u8(1),
            Self::Middle => w.write_u8(2),
            Self::Right => w.write_u8(3),
            Self::Extra(n) => {
                w.write_u8(4);
                w.write_u8(n);
            }
        }
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            0 => Ok(Self::None),
            1 => Ok(Self::Left),
            2 => Ok(Self::Middle),
            3 => Ok(Self::Right),
            4 => Ok(Self::Extra(r.read_u8()?)),
            other => Err(ProtocolError::InvalidValue {
                field: "mouse_button",
                detail: format!("unknown tag {other}"),
            }),
        }
    }
}

/// Capability-gated ordered one-shot terminal events delivered via `TERMINAL_EVENT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    Bell,
    ClipboardSet {
        target: ClipboardTarget,
        data: Vec<u8>,
    },
    Progress {
        state: ProgressState,
        percent: u8,
    },
    HyperlinkDefine {
        hyperlink_id: u32,
        uri: String,
        id_param: Option<String>,
    },
    FocusChanged {
        focused: bool,
    },
    MouseModeChanged {
        tracking: MouseTrackingMode,
        sgr_encoding: bool,
    },
    /// Interactive ownership on this terminal changed (acquired, taken over, or released).
    /// Gated by `CAP_OWNERSHIP_TAKEOVER`.
    OwnershipChanged {
        /// `true` if any client currently holds interactive ownership on this terminal.
        owner_connected: bool,
        /// `true` if the receiving client is the active interactive owner.
        is_owner: bool,
    },
}

impl TerminalEvent {
    pub const fn required_capability(&self) -> Capabilities {
        match self {
            Self::Bell => Capabilities::EVENTS_BELL,
            Self::ClipboardSet { .. } => Capabilities::EVENTS_CLIPBOARD,
            Self::Progress { .. } => Capabilities::EVENTS_PROGRESS,
            Self::HyperlinkDefine { .. } => Capabilities::EVENTS_HYPERLINKS,
            Self::FocusChanged { .. } => Capabilities::EVENTS_FOCUS,
            Self::MouseModeChanged { .. } => Capabilities::EVENTS_MOUSE,
            Self::OwnershipChanged { .. } => Capabilities::OWNERSHIP_TAKEOVER,
        }
    }

    pub(crate) fn encode(&self, w: &mut WireWriter) -> Result<(), ProtocolError> {
        match self {
            Self::Bell => w.write_u8(1),
            Self::ClipboardSet { target, data } => {
                w.write_u8(2);
                w.write_u8(*target as u8);
                w.write_bytes_u32("clipboard.data", data, MAX_PASTE_LEN)?;
            }
            Self::Progress { state, percent } => {
                if *percent > 100 {
                    return Err(ProtocolError::InvalidValue {
                        field: "progress.percent",
                        detail: format!("percent {percent} exceeds 100"),
                    });
                }
                w.write_u8(3);
                w.write_u8(*state as u8);
                w.write_u8(*percent);
            }
            Self::HyperlinkDefine {
                hyperlink_id,
                uri,
                id_param,
            } => {
                if *hyperlink_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "hyperlink_id",
                        detail: "hyperlink_id must be non-zero".into(),
                    });
                }
                w.write_u8(4);
                w.write_u32(*hyperlink_id);
                w.write_str_u16("hyperlink.uri", uri, MAX_HYPERLINK_URI_LEN)?;
                w.write_opt_str_u16("hyperlink.id_param", id_param.as_deref(), 256)?;
            }
            Self::FocusChanged { focused } => {
                w.write_u8(5);
                w.write_bool(*focused);
            }
            Self::MouseModeChanged {
                tracking,
                sgr_encoding,
            } => {
                w.write_u8(6);
                w.write_u8(*tracking as u8);
                w.write_bool(*sgr_encoding);
            }
            Self::OwnershipChanged {
                owner_connected,
                is_owner,
            } => {
                if *is_owner && !*owner_connected {
                    return Err(ProtocolError::InvalidValue {
                        field: "ownership_changed",
                        detail: "is_owner cannot be true when owner_connected is false".into(),
                    });
                }
                w.write_u8(7);
                w.write_bool(*owner_connected);
                w.write_bool(*is_owner);
            }
        }
        Ok(())
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            1 => Ok(Self::Bell),
            2 => {
                let target = ClipboardTarget::from_u8(r.read_u8()?)?;
                let data = r.read_bytes_u32("clipboard.data", MAX_PASTE_LEN)?;
                Ok(Self::ClipboardSet { target, data })
            }
            3 => {
                let state = ProgressState::from_u8(r.read_u8()?)?;
                let percent = r.read_u8()?;
                if percent > 100 {
                    return Err(ProtocolError::InvalidValue {
                        field: "progress.percent",
                        detail: format!("percent {percent} exceeds 100"),
                    });
                }
                Ok(Self::Progress { state, percent })
            }
            4 => {
                let hyperlink_id = r.read_u32()?;
                if hyperlink_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "hyperlink_id",
                        detail: "hyperlink_id must be non-zero".into(),
                    });
                }
                let uri = r.read_str_u16("hyperlink.uri", MAX_HYPERLINK_URI_LEN)?;
                let id_param = r.read_opt_str_u16("hyperlink.id_param", 256)?;
                Ok(Self::HyperlinkDefine {
                    hyperlink_id,
                    uri,
                    id_param,
                })
            }
            5 => Ok(Self::FocusChanged {
                focused: r.read_bool("focus.focused")?,
            }),
            6 => Ok(Self::MouseModeChanged {
                tracking: MouseTrackingMode::from_u8(r.read_u8()?)?,
                sgr_encoding: r.read_bool("mouse.sgr_encoding")?,
            }),
            7 => {
                let owner_connected = r.read_bool("ownership.owner_connected")?;
                let is_owner = r.read_bool("ownership.is_owner")?;
                if is_owner && !owner_connected {
                    return Err(ProtocolError::InvalidValue {
                        field: "ownership_changed",
                        detail: "is_owner cannot be true when owner_connected is false".into(),
                    });
                }
                Ok(Self::OwnershipChanged {
                    owner_connected,
                    is_owner,
                })
            }
            other => Err(ProtocolError::InvalidValue {
                field: "terminal_event",
                detail: format!("unknown event tag {other}"),
            }),
        }
    }
}

/// Anchor positioning a `SCROLLBACK_GET` history query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbackAnchor {
    /// Offset in physical rows from the bottom of scrollback (`0` = most recent scrollback rows).
    OffsetFromBottom(u32),
    /// Return rows strictly older than this stable 1-based `line_id` (`line_id < anchor`).
    BeforeLineId(u64),
    /// Return rows starting at or after this stable 1-based `line_id` (`line_id >= anchor`).
    FromLineId(u64),
}

impl ScrollbackAnchor {
    pub(crate) fn encode(&self, w: &mut WireWriter) -> Result<(), ProtocolError> {
        match *self {
            Self::OffsetFromBottom(offset) => {
                w.write_u8(0);
                w.write_u32(offset);
            }
            Self::BeforeLineId(line_id) => {
                if line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.before_line_id",
                        detail: "line_id must be >= 1".into(),
                    });
                }
                w.write_u8(1);
                w.write_u64(line_id);
            }
            Self::FromLineId(line_id) => {
                if line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.from_line_id",
                        detail: "line_id must be >= 1".into(),
                    });
                }
                w.write_u8(2);
                w.write_u64(line_id);
            }
        }
        Ok(())
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            0 => Ok(Self::OffsetFromBottom(r.read_u32()?)),
            1 => {
                let line_id = r.read_u64()?;
                if line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.before_line_id",
                        detail: "line_id must be >= 1".into(),
                    });
                }
                Ok(Self::BeforeLineId(line_id))
            }
            2 => {
                let line_id = r.read_u64()?;
                if line_id == 0 {
                    return Err(ProtocolError::InvalidValue {
                        field: "scrollback.from_line_id",
                        detail: "line_id must be >= 1".into(),
                    });
                }
                Ok(Self::FromLineId(line_id))
            }
            other => Err(ProtocolError::InvalidValue {
                field: "scrollback.anchor",
                detail: format!("unknown anchor tag {other}"),
            }),
        }
    }
}

/// Explicit status & truncation metadata bitflags on `SCROLLBACK_PAGE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollbackPageFlags(pub u16);

impl ScrollbackPageFlags {
    pub const NONE: Self = Self(0);
    /// Additional retained scrollback rows exist older than `first_line_id`.
    pub const HAS_MORE_OLDER: u16 = 0x0001;
    /// Oldest scrollback history was pruned/truncated due to bounded history capacity.
    pub const HISTORY_TRUNCATED: u16 = 0x0002;
    /// The requested anchor referenced lines that were evicted/truncated from history.
    pub const ANCHOR_EVICTED: u16 = 0x0004;
    /// Alternate screen buffer is currently active (primary scrollback is hidden; 0 rows returned).
    pub const ALT_SCREEN_ACTIVE: u16 = 0x0008;

    const KNOWN_MASK: u16 = Self::HAS_MORE_OLDER
        | Self::HISTORY_TRUNCATED
        | Self::ANCHOR_EVICTED
        | Self::ALT_SCREEN_ACTIVE;

    pub const fn has_more_older(self) -> bool {
        (self.0 & Self::HAS_MORE_OLDER) != 0
    }

    pub const fn is_history_truncated(self) -> bool {
        (self.0 & Self::HISTORY_TRUNCATED) != 0
    }

    pub const fn is_anchor_evicted(self) -> bool {
        (self.0 & Self::ANCHOR_EVICTED) != 0
    }

    pub const fn is_alt_screen_active(self) -> bool {
        (self.0 & Self::ALT_SCREEN_ACTIVE) != 0
    }

    pub fn validate(self) -> Result<(), ProtocolError> {
        if (self.0 & !Self::KNOWN_MASK) != 0 {
            return Err(ProtocolError::InvalidValue {
                field: "scrollback.flags",
                detail: format!("unknown scrollback page flags 0x{:04x}", self.0),
            });
        }
        Ok(())
    }
}

/// Rich live metadata returned by `TERMINAL_DESCRIBE_RESPONSE` (`CAP_TERMINAL_METADATA`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalDetails {
    pub info: TerminalInfo,
    /// Live working directory (resolved via OSC 7 + OS process lookup, falling back to spawn cwd).
    pub cwd: String,
    /// OS PID of the spawned child process (`None` when exited or restorable).
    pub shell_pid: Option<u32>,
    /// OS PID of the foreground process group on the PTY (`None` when exited/restorable or unavailable).
    pub foreground_pid: Option<u32>,
    /// Short executable name (`comm`) of the foreground process (`None` if unavailable).
    pub foreground_comm: Option<String>,
    /// Spawn argv of the terminal.
    pub argv: Vec<String>,
    /// Mutable key-value string labels stored on this terminal.
    pub labels: BTreeMap<String, String>,
    /// `true` if an active interactive owner is currently attached to this terminal.
    pub owner_connected: bool,
    /// Total number of currently subscribed viewers (owner + read-only observers).
    pub subscriber_count: u32,
}

impl TerminalDetails {
    pub fn downgrade_for_caps(&mut self, negotiated_caps: Capabilities) {
        self.info.downgrade_for_caps(negotiated_caps);
    }

    pub(crate) fn encode(&self, w: &mut WireWriter) -> Result<(), ProtocolError> {
        self.info.encode(w)?;
        w.write_str_u16("details.cwd", &self.cwd, MAX_ARG_STR_LEN)?;
        match self.shell_pid {
            Some(pid) => {
                w.write_bool(true);
                w.write_u32(pid);
            }
            None => w.write_bool(false),
        }
        match self.foreground_pid {
            Some(pid) => {
                w.write_bool(true);
                w.write_u32(pid);
            }
            None => w.write_bool(false),
        }
        w.write_opt_str_u16(
            "details.foreground_comm",
            self.foreground_comm.as_deref(),
            MAX_COMM_LEN,
        )?;
        if self.argv.len() > MAX_ARGV_COUNT {
            return Err(ProtocolError::LimitExceeded {
                field: "details.argv",
                len: self.argv.len(),
                max: MAX_ARGV_COUNT,
            });
        }
        w.write_u16(self.argv.len() as u16);
        for arg in &self.argv {
            w.write_str_u16("details.argv[]", arg, MAX_ARG_STR_LEN)?;
        }
        encode_labels_map(w, &self.labels)?;
        w.write_bool(self.owner_connected);
        w.write_u32(self.subscriber_count);
        Ok(())
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        let info = TerminalInfo::decode(r)?;
        let cwd = r.read_str_u16("details.cwd", MAX_ARG_STR_LEN)?;
        let shell_pid = if r.read_bool("details.has_shell_pid")? {
            Some(r.read_u32()?)
        } else {
            None
        };
        let foreground_pid = if r.read_bool("details.has_foreground_pid")? {
            Some(r.read_u32()?)
        } else {
            None
        };
        let foreground_comm = r.read_opt_str_u16("details.foreground_comm", MAX_COMM_LEN)?;
        let argc = usize::from(r.read_u16()?);
        if argc > MAX_ARGV_COUNT {
            return Err(ProtocolError::LimitExceeded {
                field: "details.argv",
                len: argc,
                max: MAX_ARGV_COUNT,
            });
        }
        let mut argv = Vec::with_capacity(argc);
        for _ in 0..argc {
            argv.push(r.read_str_u16("details.argv[]", MAX_ARG_STR_LEN)?);
        }
        let labels = decode_labels_map(r)?;
        let owner_connected = r.read_bool("details.owner_connected")?;
        let subscriber_count = r.read_u32()?;
        Ok(Self {
            info,
            cwd,
            shell_pid,
            foreground_pid,
            foreground_comm,
            argv,
            labels,
            owner_connected,
            subscriber_count,
        })
    }
}

pub(crate) fn encode_labels_map(
    w: &mut WireWriter,
    labels: &BTreeMap<String, String>,
) -> Result<(), ProtocolError> {
    if labels.len() > MAX_LABELS_COUNT {
        return Err(ProtocolError::LimitExceeded {
            field: "labels",
            len: labels.len(),
            max: MAX_LABELS_COUNT,
        });
    }
    w.write_u16(labels.len() as u16);
    for (k, v) in labels {
        if k.is_empty() {
            return Err(ProtocolError::InvalidValue {
                field: "labels.key",
                detail: "label key must be non-empty".into(),
            });
        }
        w.write_str_u16("labels.key", k, MAX_LABEL_KEY_LEN)?;
        w.write_str_u16("labels.val", v, MAX_LABEL_VAL_LEN)?;
    }
    Ok(())
}

pub(crate) fn decode_labels_map(
    r: &mut WireReader<'_>,
) -> Result<BTreeMap<String, String>, ProtocolError> {
    let count = usize::from(r.read_u16()?);
    if count > MAX_LABELS_COUNT {
        return Err(ProtocolError::LimitExceeded {
            field: "labels",
            len: count,
            max: MAX_LABELS_COUNT,
        });
    }
    let mut labels = BTreeMap::new();
    for _ in 0..count {
        let k = r.read_str_u16("labels.key", MAX_LABEL_KEY_LEN)?;
        if k.is_empty() {
            return Err(ProtocolError::InvalidValue {
                field: "labels.key",
                detail: "label key must be non-empty".into(),
            });
        }
        let v = r.read_str_u16("labels.val", MAX_LABEL_VAL_LEN)?;
        labels.insert(k, v);
    }
    Ok(labels)
}

/// Global daemon lifecycle push event delivered via `LIFECYCLE_EVENT` (`CAP_LIFECYCLE_EVENTS`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleEvent {
    Created {
        info: TerminalInfo,
    },
    Respawned {
        info: TerminalInfo,
    },
    Exited {
        terminal_ref: TerminalRef,
        exit_code: Option<i32>,
        signal: Option<u32>,
    },
    Closed {
        terminal_ref: TerminalRef,
    },
    TitleChanged {
        terminal_ref: TerminalRef,
        title: String,
    },
    CwdChanged {
        terminal_ref: TerminalRef,
        cwd: String,
    },
}

impl LifecycleEvent {
    pub fn downgrade_for_caps(&mut self, negotiated_caps: Capabilities) {
        match self {
            Self::Created { info } | Self::Respawned { info } => {
                info.downgrade_for_caps(negotiated_caps);
            }
            Self::Exited { .. }
            | Self::Closed { .. }
            | Self::TitleChanged { .. }
            | Self::CwdChanged { .. } => {}
        }
    }

    pub(crate) fn encode(&self, w: &mut WireWriter) -> Result<(), ProtocolError> {
        match self {
            Self::Created { info } => {
                w.write_u8(1);
                info.encode(w)?;
            }
            Self::Respawned { info } => {
                w.write_u8(2);
                info.encode(w)?;
            }
            Self::Exited {
                terminal_ref,
                exit_code,
                signal,
            } => {
                w.write_u8(3);
                terminal_ref.encode(w);
                match exit_code {
                    Some(c) => {
                        w.write_bool(true);
                        w.write_i32(*c);
                    }
                    None => w.write_bool(false),
                }
                match signal {
                    Some(s) => {
                        w.write_bool(true);
                        w.write_u32(*s);
                    }
                    None => w.write_bool(false),
                }
            }
            Self::Closed { terminal_ref } => {
                w.write_u8(4);
                terminal_ref.encode(w);
            }
            Self::TitleChanged {
                terminal_ref,
                title,
            } => {
                w.write_u8(5);
                terminal_ref.encode(w);
                w.write_str_u16("lifecycle.title", title, MAX_TITLE_LEN)?;
            }
            Self::CwdChanged { terminal_ref, cwd } => {
                w.write_u8(6);
                terminal_ref.encode(w);
                w.write_str_u16("lifecycle.cwd", cwd, MAX_ARG_STR_LEN)?;
            }
        }
        Ok(())
    }

    pub(crate) fn decode(r: &mut WireReader<'_>) -> Result<Self, ProtocolError> {
        match r.read_u8()? {
            1 => Ok(Self::Created {
                info: TerminalInfo::decode(r)?,
            }),
            2 => Ok(Self::Respawned {
                info: TerminalInfo::decode(r)?,
            }),
            3 => {
                let terminal_ref = TerminalRef::decode(r)?;
                let exit_code = if r.read_bool("lifecycle.exit_code_present")? {
                    Some(r.read_i32()?)
                } else {
                    None
                };
                let signal = if r.read_bool("lifecycle.signal_present")? {
                    Some(r.read_u32()?)
                } else {
                    None
                };
                Ok(Self::Exited {
                    terminal_ref,
                    exit_code,
                    signal,
                })
            }
            4 => Ok(Self::Closed {
                terminal_ref: TerminalRef::decode(r)?,
            }),
            5 => Ok(Self::TitleChanged {
                terminal_ref: TerminalRef::decode(r)?,
                title: r.read_str_u16("lifecycle.title", MAX_TITLE_LEN)?,
            }),
            6 => Ok(Self::CwdChanged {
                terminal_ref: TerminalRef::decode(r)?,
                cwd: r.read_str_u16("lifecycle.cwd", MAX_ARG_STR_LEN)?,
            }),
            other => Err(ProtocolError::InvalidValue {
                field: "lifecycle_event",
                detail: format!("unknown lifecycle event tag {other}"),
            }),
        }
    }
}

/// Validate that grid dimensions are non-zero and within protocol limits.
pub fn validate_grid_dims(cols: u16, rows: u16) -> Result<(), ProtocolError> {
    if cols == 0 || cols > MAX_GRID_COLS {
        return Err(ProtocolError::InvalidValue {
            field: "cols",
            detail: format!("cols {cols} outside valid range 1..={MAX_GRID_COLS}"),
        });
    }
    if rows == 0 || rows > MAX_GRID_ROWS {
        return Err(ProtocolError::InvalidValue {
            field: "rows",
            detail: format!("rows {rows} outside valid range 1..={MAX_GRID_ROWS}"),
        });
    }
    Ok(())
}
