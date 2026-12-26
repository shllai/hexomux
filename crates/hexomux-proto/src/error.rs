use std::fmt;
use std::io;

/// Wire-level error codes returned inside `Message::Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum ErrorCode {
    /// Generic unspecified server error.
    Internal = 1,
    /// Protocol version in frame header or `HELLO` is not supported.
    UnsupportedVersion = 2,
    /// Frame or message payload violated protocol framing/encoding rules.
    InvalidFrame = 3,
    /// Opcode is unknown or invalid in the current connection state (e.g. before `HELLO`).
    InvalidOpcode = 4,
    /// Message uses a capability that was not negotiated in `HELLO`/`WELCOME`.
    CapabilityNotNegotiated = 5,
    /// Referenced `terminal_id` does not exist.
    TerminalNotFound = 6,
    /// Referenced `incarnation` does not match the terminal's current incarnation.
    IncarnationMismatch = 7,
    /// Request parameters failed validation (bounds, grid size, paste length, etc.).
    InvalidArgument = 8,
    /// Resource or frame limit exceeded.
    LimitExceeded = 9,
    /// Terminal is no longer running (e.g., input/resize sent to an exited terminal).
    TerminalExited = 10,
    /// Client is a read-only observer or is not the active interactive owner of the terminal.
    ReadOnly = 11,
}

impl ErrorCode {
    pub const fn to_u16(self) -> u16 {
        self as u16
    }

    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Internal),
            2 => Some(Self::UnsupportedVersion),
            3 => Some(Self::InvalidFrame),
            4 => Some(Self::InvalidOpcode),
            5 => Some(Self::CapabilityNotNegotiated),
            6 => Some(Self::TerminalNotFound),
            7 => Some(Self::IncarnationMismatch),
            8 => Some(Self::InvalidArgument),
            9 => Some(Self::LimitExceeded),
            10 => Some(Self::TerminalExited),
            11 => Some(Self::ReadOnly),
            _ => None,
        }
    }
}

/// Errors produced when encoding, decoding, framing, reassembling, or transporting v1 messages.
#[derive(Debug)]
pub enum ProtocolError {
    /// Underlying I/O error.
    Io(io::Error),
    /// Frame did not begin with the `"HMXP"` magic bytes.
    InvalidMagic([u8; 4]),
    /// Frame header or handshake specified an unsupported protocol version.
    UnsupportedVersion {
        found: u16,
        supported_min: u16,
        supported_max: u16,
    },
    /// Reserved header field was non-zero.
    NonZeroReserved(u16),
    /// Unknown or invalid header flags were set.
    InvalidFlags(u16),
    /// Frame payload exceeded the allowed maximum length.
    FrameTooLarge { len: u32, max: u32 },
    /// Reassembled logical message exceeded the maximum allowed length.
    MessageTooLarge { len: usize, max: usize },
    /// Unknown message opcode.
    UnknownOpcode(u16),
    /// Buffer ended before expected field could be read.
    UnexpectedEof,
    /// Trailing unread bytes remained after decoding a payload.
    TrailingBytes(usize),
    /// String payload was not valid UTF-8.
    InvalidUtf8,
    /// Enum discriminant or bitmask was invalid.
    InvalidValue { field: &'static str, detail: String },
    /// A value exceeded a protocol bound (e.g. grid size, paste length, grapheme length).
    LimitExceeded {
        field: &'static str,
        len: usize,
        max: usize,
    },
    /// Fragmentation header or sequence violated protocol rules.
    FragmentError(String),
    /// Socket path or permission violation.
    Transport(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidMagic(m) => write!(f, "invalid protocol magic: {m:02x?}"),
            Self::UnsupportedVersion {
                found,
                supported_min,
                supported_max,
            } => write!(
                f,
                "unsupported protocol version {found} (supported: {supported_min}..={supported_max})"
            ),
            Self::NonZeroReserved(v) => write!(f, "non-zero reserved header field: 0x{v:04x}"),
            Self::InvalidFlags(v) => write!(f, "invalid frame flags: 0x{v:04x}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "frame payload length {len} exceeds maximum {max}")
            }
            Self::MessageTooLarge { len, max } => {
                write!(f, "reassembled message length {len} exceeds maximum {max}")
            }
            Self::UnknownOpcode(op) => write!(f, "unknown opcode: 0x{op:04x}"),
            Self::UnexpectedEof => write!(f, "unexpected end of buffer while decoding"),
            Self::TrailingBytes(n) => write!(f, "{n} unexpected trailing bytes in payload"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 sequence in payload"),
            Self::InvalidValue { field, detail } => {
                write!(f, "invalid value for {field}: {detail}")
            }
            Self::LimitExceeded { field, len, max } => {
                write!(f, "{field} length {len} exceeds maximum {max}")
            }
            Self::FragmentError(msg) => write!(f, "fragmentation error: {msg}"),
            Self::Transport(msg) => write!(f, "transport error: {msg}"),
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ProtocolError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
