use std::collections::HashMap;

use crate::error::ProtocolError;

/// Four-byte ASCII magic prefix on every HexoMux wire frame: `"HMXP"`.
pub const PROTOCOL_MAGIC: [u8; 4] = *b"HMXP";

/// Wire Protocol version 1.
pub const PROTOCOL_VERSION_V1: u16 = 1;

/// Fixed byte length of a wire frame header.
pub const FRAME_HEADER_LEN: usize = 20;

/// Fixed byte length of a fragment header inside a fragmented frame payload.
pub const FRAGMENT_HEADER_LEN: usize = 8;

/// Minimum negotiable single-frame payload ceiling (16 KiB).
pub const MIN_FRAME_PAYLOAD_LEN: u32 = 16 * 1024;

/// Default single-frame payload ceiling (256 KiB).
pub const DEFAULT_MAX_FRAME_PAYLOAD_LEN: u32 = 256 * 1024;

/// Hard upper bound on a single wire frame's payload (1 MiB).
pub const MAX_FRAME_PAYLOAD_LEN: u32 = 1024 * 1024;

/// Hard upper bound on a reassembled fragmented logical message (8 MiB).
pub const MAX_REASSEMBLED_MESSAGE_LEN: usize = 8 * 1024 * 1024;

/// Maximum number of fragments allowed for a single logical message.
pub const MAX_FRAGMENT_COUNT: u16 = 64;

/// Maximum number of concurrent in-flight fragmented streams per connection.
pub const MAX_INFLIGHT_FRAGMENT_STREAMS: usize = 64;

/// Frame header bitflags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameFlags(pub u16);

impl FrameFlags {
    pub const NONE: Self = Self(0);
    /// Payload begins with an 8-byte `FragmentHeader`.
    pub const FRAGMENTED: u16 = 0x0001;
    /// First fragment of a fragmented logical message (`fragment_index == 0`).
    pub const FRAGMENT_FIRST: u16 = 0x0002;
    /// Final fragment of a fragmented logical message (`fragment_index + 1 == fragment_count`).
    pub const FRAGMENT_LAST: u16 = 0x0004;

    const KNOWN_MASK: u16 = Self::FRAGMENTED | Self::FRAGMENT_FIRST | Self::FRAGMENT_LAST;

    pub const fn is_fragmented(self) -> bool {
        (self.0 & Self::FRAGMENTED) != 0
    }

    pub const fn is_first(self) -> bool {
        (self.0 & Self::FRAGMENT_FIRST) != 0
    }

    pub const fn is_last(self) -> bool {
        (self.0 & Self::FRAGMENT_LAST) != 0
    }

    pub fn validate(self) -> Result<(), ProtocolError> {
        if (self.0 & !Self::KNOWN_MASK) != 0 {
            return Err(ProtocolError::InvalidFlags(self.0));
        }
        if !self.is_fragmented() && (self.is_first() || self.is_last()) {
            return Err(ProtocolError::InvalidFlags(self.0));
        }
        Ok(())
    }
}

/// Decoded 20-byte wire frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub version: u16,
    pub opcode: u16,
    pub flags: FrameFlags,
    pub request_id: u32,
    pub payload_len: u32,
}

impl FrameHeader {
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&PROTOCOL_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.opcode.to_le_bytes());
        out[8..10].copy_from_slice(&self.flags.0.to_le_bytes());
        // bytes 10..12 are reserved = 0
        out[12..16].copy_from_slice(&self.request_id.to_le_bytes());
        out[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    /// Decode and strictly validate a 20-byte wire header against Protocol v1 and `max_frame_payload`.
    pub fn decode(
        bytes: &[u8; FRAME_HEADER_LEN],
        max_frame_payload: u32,
    ) -> Result<Self, ProtocolError> {
        let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if magic != PROTOCOL_MAGIC {
            return Err(ProtocolError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != PROTOCOL_VERSION_V1 {
            return Err(ProtocolError::UnsupportedVersion {
                found: version,
                supported_min: PROTOCOL_VERSION_V1,
                supported_max: PROTOCOL_VERSION_V1,
            });
        }
        let opcode = u16::from_le_bytes([bytes[6], bytes[7]]);
        let flags = FrameFlags(u16::from_le_bytes([bytes[8], bytes[9]]));
        flags.validate()?;
        let reserved = u16::from_le_bytes([bytes[10], bytes[11]]);
        if reserved != 0 {
            return Err(ProtocolError::NonZeroReserved(reserved));
        }
        let request_id = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let payload_len = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let effective_max = max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN);
        if payload_len > effective_max {
            return Err(ProtocolError::FrameTooLarge {
                len: payload_len,
                max: effective_max,
            });
        }
        Ok(Self {
            version,
            opcode,
            flags,
            request_id,
            payload_len,
        })
    }
}

/// A single framed binary packet on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn unfragmented(
        opcode: u16,
        request_id: u32,
        payload: Vec<u8>,
    ) -> Result<Self, ProtocolError> {
        let payload_len =
            u32::try_from(payload.len()).map_err(|_| ProtocolError::FrameTooLarge {
                len: u32::MAX,
                max: MAX_FRAME_PAYLOAD_LEN,
            })?;
        if payload_len > MAX_FRAME_PAYLOAD_LEN {
            return Err(ProtocolError::FrameTooLarge {
                len: payload_len,
                max: MAX_FRAME_PAYLOAD_LEN,
            });
        }
        Ok(Self {
            header: FrameHeader {
                version: PROTOCOL_VERSION_V1,
                opcode,
                flags: FrameFlags::NONE,
                request_id,
                payload_len,
            },
            payload,
        })
    }

    /// Encode this frame into a contiguous wire byte vector (`header || payload`).
    pub fn encode_to_vec(&self) -> Result<Vec<u8>, ProtocolError> {
        if self.payload.len() != self.header.payload_len as usize {
            return Err(ProtocolError::InvalidValue {
                field: "payload_len",
                detail: format!(
                    "header payload_len {} != actual payload length {}",
                    self.header.payload_len,
                    self.payload.len()
                ),
            });
        }
        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Decode a single frame from a byte slice, returning `(Frame, bytes_consumed)`.
    pub fn decode_from_slice(
        input: &[u8],
        max_frame_payload: u32,
    ) -> Result<(Self, usize), ProtocolError> {
        if input.len() < FRAME_HEADER_LEN {
            return Err(ProtocolError::UnexpectedEof);
        }
        let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
        hdr_bytes.copy_from_slice(&input[..FRAME_HEADER_LEN]);
        let header = FrameHeader::decode(&hdr_bytes, max_frame_payload)?;
        let total = FRAME_HEADER_LEN + header.payload_len as usize;
        if input.len() < total {
            return Err(ProtocolError::UnexpectedEof);
        }
        let payload = input[FRAME_HEADER_LEN..total].to_vec();
        Ok((Self { header, payload }, total))
    }
}

/// 8-byte header prepended to the payload of fragmented frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentHeader {
    pub stream_id: u32,
    pub fragment_index: u16,
    pub fragment_count: u16,
}

impl FragmentHeader {
    pub fn encode(&self) -> [u8; FRAGMENT_HEADER_LEN] {
        let mut out = [0u8; FRAGMENT_HEADER_LEN];
        out[0..4].copy_from_slice(&self.stream_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.fragment_index.to_le_bytes());
        out[6..8].copy_from_slice(&self.fragment_count.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < FRAGMENT_HEADER_LEN {
            return Err(ProtocolError::FragmentError(
                "fragment payload shorter than 8-byte FragmentHeader".into(),
            ));
        }
        let stream_id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let fragment_index = u16::from_le_bytes([bytes[4], bytes[5]]);
        let fragment_count = u16::from_le_bytes([bytes[6], bytes[7]]);
        if fragment_count == 0 || fragment_count > MAX_FRAGMENT_COUNT {
            return Err(ProtocolError::FragmentError(format!(
                "invalid fragment_count {fragment_count} (allowed 1..={MAX_FRAGMENT_COUNT})"
            )));
        }
        if fragment_index >= fragment_count {
            return Err(ProtocolError::FragmentError(format!(
                "fragment_index {fragment_index} >= fragment_count {fragment_count}"
            )));
        }
        Ok(Self {
            stream_id,
            fragment_index,
            fragment_count,
        })
    }
}

/// Split a logical message payload into one or more bounded wire frames.
///
/// If `payload.len() <= max_frame_payload`, returns a single unfragmented frame.
/// Otherwise emits `FLAG_FRAGMENTED` frames using `stream_id`.
pub fn fragment_payload(
    opcode: u16,
    request_id: u32,
    payload: &[u8],
    max_frame_payload: u32,
    stream_id: u32,
) -> Result<Vec<Frame>, ProtocolError> {
    if payload.len() > MAX_REASSEMBLED_MESSAGE_LEN {
        return Err(ProtocolError::MessageTooLarge {
            len: payload.len(),
            max: MAX_REASSEMBLED_MESSAGE_LEN,
        });
    }
    let effective_max = max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN) as usize;
    if effective_max <= FRAGMENT_HEADER_LEN {
        return Err(ProtocolError::InvalidValue {
            field: "max_frame_payload",
            detail: format!("must exceed fragment header size ({FRAGMENT_HEADER_LEN} bytes)"),
        });
    }

    if payload.len() <= effective_max {
        return Ok(vec![Frame::unfragmented(
            opcode,
            request_id,
            payload.to_vec(),
        )?]);
    }

    let chunk_cap = effective_max - FRAGMENT_HEADER_LEN;
    let total_chunks = payload.len().div_ceil(chunk_cap);
    if total_chunks > usize::from(MAX_FRAGMENT_COUNT) {
        return Err(ProtocolError::FragmentError(format!(
            "message requires {total_chunks} fragments, exceeding max {MAX_FRAGMENT_COUNT}"
        )));
    }
    let fragment_count = total_chunks as u16;
    let mut frames = Vec::with_capacity(total_chunks);

    for (idx, chunk) in payload.chunks(chunk_cap).enumerate() {
        let fragment_index = idx as u16;
        let mut flags = FrameFlags::FRAGMENTED;
        if fragment_index == 0 {
            flags |= FrameFlags::FRAGMENT_FIRST;
        }
        if fragment_index + 1 == fragment_count {
            flags |= FrameFlags::FRAGMENT_LAST;
        }
        let frag_hdr = FragmentHeader {
            stream_id,
            fragment_index,
            fragment_count,
        };
        let mut frame_payload = Vec::with_capacity(FRAGMENT_HEADER_LEN + chunk.len());
        frame_payload.extend_from_slice(&frag_hdr.encode());
        frame_payload.extend_from_slice(chunk);

        frames.push(Frame {
            header: FrameHeader {
                version: PROTOCOL_VERSION_V1,
                opcode,
                flags: FrameFlags(flags),
                request_id,
                payload_len: frame_payload.len() as u32,
            },
            payload: frame_payload,
        });
    }

    Ok(frames)
}

/// A complete logical message after optional fragment reassembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledMessage {
    pub opcode: u16,
    pub request_id: u32,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
struct InflightStream {
    opcode: u16,
    request_id: u32,
    fragment_count: u16,
    next_index: u16,
    buf: Vec<u8>,
}

/// Bounded stateful reassembler for interleaved fragmented wire frames.
#[derive(Debug, Default)]
pub struct FragmentReassembler {
    inflight: HashMap<u32, InflightStream>,
}

impl FragmentReassembler {
    pub fn new() -> Self {
        Self {
            inflight: HashMap::new(),
        }
    }

    pub fn inflight_count(&self) -> usize {
        self.inflight.len()
    }

    pub fn clear(&mut self) {
        self.inflight.clear();
    }

    /// Feed a validated wire `Frame`.
    /// Returns `Ok(Some(ReassembledMessage))` when a complete logical message is ready,
    /// or `Ok(None)` if waiting for additional fragments.
    pub fn push(&mut self, frame: Frame) -> Result<Option<ReassembledMessage>, ProtocolError> {
        frame.header.flags.validate()?;

        if !frame.header.flags.is_fragmented() {
            return Ok(Some(ReassembledMessage {
                opcode: frame.header.opcode,
                request_id: frame.header.request_id,
                payload: frame.payload,
            }));
        }

        let frag_hdr = FragmentHeader::decode(&frame.payload)?;
        let chunk = &frame.payload[FRAGMENT_HEADER_LEN..];

        let expected_first = frag_hdr.fragment_index == 0;
        let expected_last = frag_hdr.fragment_index + 1 == frag_hdr.fragment_count;
        if frame.header.flags.is_first() != expected_first {
            return Err(ProtocolError::FragmentError(format!(
                "FRAGMENT_FIRST flag mismatch for fragment_index {}",
                frag_hdr.fragment_index
            )));
        }
        if frame.header.flags.is_last() != expected_last {
            return Err(ProtocolError::FragmentError(format!(
                "FRAGMENT_LAST flag mismatch for fragment_index {}/{}",
                frag_hdr.fragment_index, frag_hdr.fragment_count
            )));
        }

        if frag_hdr.fragment_index == 0 {
            if self.inflight.contains_key(&frag_hdr.stream_id) {
                return Err(ProtocolError::FragmentError(format!(
                    "duplicate stream_id {} already in flight",
                    frag_hdr.stream_id
                )));
            }
            if frag_hdr.fragment_count == 1 {
                if chunk.len() > MAX_REASSEMBLED_MESSAGE_LEN {
                    return Err(ProtocolError::MessageTooLarge {
                        len: chunk.len(),
                        max: MAX_REASSEMBLED_MESSAGE_LEN,
                    });
                }
                return Ok(Some(ReassembledMessage {
                    opcode: frame.header.opcode,
                    request_id: frame.header.request_id,
                    payload: chunk.to_vec(),
                }));
            }
            if self.inflight.len() >= MAX_INFLIGHT_FRAGMENT_STREAMS {
                return Err(ProtocolError::FragmentError(format!(
                    "exceeded max in-flight fragment streams ({MAX_INFLIGHT_FRAGMENT_STREAMS})"
                )));
            }
            if chunk.len() > MAX_REASSEMBLED_MESSAGE_LEN {
                return Err(ProtocolError::MessageTooLarge {
                    len: chunk.len(),
                    max: MAX_REASSEMBLED_MESSAGE_LEN,
                });
            }
            self.inflight.insert(
                frag_hdr.stream_id,
                InflightStream {
                    opcode: frame.header.opcode,
                    request_id: frame.header.request_id,
                    fragment_count: frag_hdr.fragment_count,
                    next_index: 1,
                    buf: chunk.to_vec(),
                },
            );
            return Ok(None);
        }

        let Some(stream) = self.inflight.get_mut(&frag_hdr.stream_id) else {
            return Err(ProtocolError::FragmentError(format!(
                "unexpected fragment for unknown stream_id {}",
                frag_hdr.stream_id
            )));
        };

        if stream.opcode != frame.header.opcode {
            let expected = stream.opcode;
            self.inflight.remove(&frag_hdr.stream_id);
            return Err(ProtocolError::FragmentError(format!(
                "opcode mismatch on stream {}: expected 0x{:04x}, got 0x{:04x}",
                frag_hdr.stream_id, expected, frame.header.opcode
            )));
        }
        if stream.request_id != frame.header.request_id {
            let expected = stream.request_id;
            self.inflight.remove(&frag_hdr.stream_id);
            return Err(ProtocolError::FragmentError(format!(
                "request_id mismatch on stream {}: expected {}, got {}",
                frag_hdr.stream_id, expected, frame.header.request_id
            )));
        }
        if stream.fragment_count != frag_hdr.fragment_count {
            let expected = stream.fragment_count;
            self.inflight.remove(&frag_hdr.stream_id);
            return Err(ProtocolError::FragmentError(format!(
                "fragment_count mismatch on stream {}: expected {}, got {}",
                frag_hdr.stream_id, expected, frag_hdr.fragment_count
            )));
        }
        if stream.next_index != frag_hdr.fragment_index {
            let expected = stream.next_index;
            self.inflight.remove(&frag_hdr.stream_id);
            return Err(ProtocolError::FragmentError(format!(
                "out-of-order fragment on stream {}: expected {}, got {}",
                frag_hdr.stream_id, expected, frag_hdr.fragment_index
            )));
        }

        let new_len =
            stream
                .buf
                .len()
                .checked_add(chunk.len())
                .ok_or(ProtocolError::MessageTooLarge {
                    len: usize::MAX,
                    max: MAX_REASSEMBLED_MESSAGE_LEN,
                })?;
        if new_len > MAX_REASSEMBLED_MESSAGE_LEN {
            self.inflight.remove(&frag_hdr.stream_id);
            return Err(ProtocolError::MessageTooLarge {
                len: new_len,
                max: MAX_REASSEMBLED_MESSAGE_LEN,
            });
        }

        stream.buf.extend_from_slice(chunk);
        stream.next_index += 1;

        if stream.next_index == stream.fragment_count {
            let Some(done) = self.inflight.remove(&frag_hdr.stream_id) else {
                return Err(ProtocolError::FragmentError(
                    "internal fragment state missing".into(),
                ));
            };
            return Ok(Some(ReassembledMessage {
                opcode: done.opcode,
                request_id: done.request_id,
                payload: done.buf,
            }));
        }

        Ok(None)
    }
}
