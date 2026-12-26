use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::Path;

use crate::error::ProtocolError;
use crate::frame::{
    FragmentReassembler, Frame, FrameHeader, DEFAULT_MAX_FRAME_PAYLOAD_LEN, FRAME_HEADER_LEN,
    MAX_FRAME_PAYLOAD_LEN,
};
use crate::message::Message;

/// Write a single validated wire frame to any `Write` stream.
pub fn write_frame<W: Write>(
    writer: &mut W,
    frame: &Frame,
    max_frame_payload: u32,
) -> Result<(), ProtocolError> {
    let effective_max = max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN);
    if frame.header.payload_len > effective_max {
        return Err(ProtocolError::FrameTooLarge {
            len: frame.header.payload_len,
            max: effective_max,
        });
    }
    if frame.payload.len() != frame.header.payload_len as usize {
        return Err(ProtocolError::InvalidValue {
            field: "payload_len",
            detail: format!(
                "header payload_len {} != actual {}",
                frame.header.payload_len,
                frame.payload.len()
            ),
        });
    }
    let hdr = frame.header.encode();
    writer.write_all(&hdr)?;
    if !frame.payload.is_empty() {
        writer.write_all(&frame.payload)?;
    }
    Ok(())
}

/// Read and validate a single wire frame from any `Read` stream.
pub fn read_frame<R: Read>(reader: &mut R, max_frame_payload: u32) -> Result<Frame, ProtocolError> {
    let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
    reader.read_exact(&mut hdr_bytes)?;
    let header = FrameHeader::decode(&hdr_bytes, max_frame_payload)?;
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty() {
        reader.read_exact(&mut payload)?;
    }
    Ok(Frame { header, payload })
}

/// Bind a local Unix domain socket listener with same-user permissions (`0o600`).
///
/// If `path`'s parent directory does not exist, it is created with mode `0o700`.
/// If `path` already exists and is a Unix socket, it is unlinked before binding;
/// non-socket files at `path` are refused to prevent accidental clobbering.
#[cfg(unix)]
pub fn bind_unix_listener(path: &Path) -> Result<UnixListener, ProtocolError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_socket() {
            std::fs::remove_file(path)?;
        } else {
            return Err(ProtocolError::Transport(format!(
                "refusing to remove non-socket path {}",
                path.display()
            )));
        }
    }

    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Connect to a local Unix domain socket stream.
#[cfg(unix)]
pub fn connect_unix_stream(path: &Path) -> Result<UnixStream, ProtocolError> {
    Ok(UnixStream::connect(path)?)
}

/// Framed Wire Protocol v1 connection wrapper over any `Read + Write` transport.
///
/// Handles outbound fragmentation and inbound fragment reassembly automatically.
pub struct FramedConn<S> {
    stream: S,
    max_frame_payload: u32,
    reassembler: FragmentReassembler,
    next_stream_id: u32,
}

impl<S> FramedConn<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            max_frame_payload: DEFAULT_MAX_FRAME_PAYLOAD_LEN,
            reassembler: FragmentReassembler::new(),
            next_stream_id: 1,
        }
    }

    pub fn max_frame_payload(&self) -> u32 {
        self.max_frame_payload
    }

    pub fn set_max_frame_payload(&mut self, max_frame_payload: u32) {
        self.max_frame_payload = max_frame_payload.min(MAX_FRAME_PAYLOAD_LEN);
    }

    pub fn stream(&self) -> &S {
        &self.stream
    }

    pub fn stream_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    pub fn into_inner(self) -> S {
        self.stream
    }

    fn alloc_stream_id(&mut self) -> u32 {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
        id
    }
}

impl<S: Write> FramedConn<S> {
    /// Encode, optionally fragment, write, and flush a logical protocol message.
    pub fn send_message(&mut self, request_id: u32, msg: &Message) -> Result<(), ProtocolError> {
        let stream_id = self.alloc_stream_id();
        let frames = msg.to_frames(request_id, self.max_frame_payload, stream_id)?;
        for frame in &frames {
            write_frame(&mut self.stream, frame, self.max_frame_payload)?;
        }
        self.stream.flush()?;
        Ok(())
    }
}

impl<S: Read> FramedConn<S> {
    /// Read wire frames until a complete logical message is decoded and returned.
    pub fn recv_message(&mut self) -> Result<(u32, Message), ProtocolError> {
        loop {
            let frame = read_frame(&mut self.stream, self.max_frame_payload)?;
            if let Some(reassembled) = self.reassembler.push(frame)? {
                return Message::from_reassembled(&reassembled);
            }
        }
    }
}
