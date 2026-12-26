use crate::error::ProtocolError;

/// Little-endian binary encoder with explicit bounds checking.
#[derive(Debug, Default)]
pub struct WireWriter {
    buf: Vec<u8>,
}

impl WireWriter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn patch_u16(&mut self, offset: usize, v: u16) {
        let bytes = v.to_le_bytes();
        self.buf[offset] = bytes[0];
        self.buf[offset + 1] = bytes[1];
    }

    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn write_bytes_u32(
        &mut self,
        field: &'static str,
        bytes: &[u8],
        max_len: usize,
    ) -> Result<(), ProtocolError> {
        if bytes.len() > max_len {
            return Err(ProtocolError::LimitExceeded {
                field,
                len: bytes.len(),
                max: max_len,
            });
        }
        let len = u32::try_from(bytes.len()).map_err(|_| ProtocolError::LimitExceeded {
            field,
            len: bytes.len(),
            max: max_len,
        })?;
        self.write_u32(len);
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    pub fn write_str_u16(
        &mut self,
        field: &'static str,
        s: &str,
        max_len: usize,
    ) -> Result<(), ProtocolError> {
        if s.len() > max_len {
            return Err(ProtocolError::LimitExceeded {
                field,
                len: s.len(),
                max: max_len,
            });
        }
        let len = u16::try_from(s.len()).map_err(|_| ProtocolError::LimitExceeded {
            field,
            len: s.len(),
            max: max_len,
        })?;
        self.write_u16(len);
        self.buf.extend_from_slice(s.as_bytes());
        Ok(())
    }

    pub fn write_str_u32(
        &mut self,
        field: &'static str,
        s: &str,
        max_len: usize,
    ) -> Result<(), ProtocolError> {
        self.write_bytes_u32(field, s.as_bytes(), max_len)
    }

    pub fn write_opt_str_u16(
        &mut self,
        field: &'static str,
        s: Option<&str>,
        max_len: usize,
    ) -> Result<(), ProtocolError> {
        match s {
            None => {
                self.write_bool(false);
                Ok(())
            }
            Some(v) => {
                self.write_bool(true);
                self.write_str_u16(field, v, max_len)
            }
        }
    }
}

/// Little-endian binary decoder with strict EOF and bounds validation.
#[derive(Debug)]
pub struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub fn finish(&self) -> Result<(), ProtocolError> {
        let rem = self.remaining();
        if rem != 0 {
            return Err(ProtocolError::TrailingBytes(rem));
        }
        Ok(())
    }

    pub fn read_exact(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(ProtocolError::UnexpectedEof)?;
        if end > self.buf.len() {
            return Err(ProtocolError::UnexpectedEof);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn read_u8(&mut self) -> Result<u8, ProtocolError> {
        let b = self.read_exact(1)?;
        Ok(b[0])
    }

    pub fn read_bool(&mut self, field: &'static str) -> Result<bool, ProtocolError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(ProtocolError::InvalidValue {
                field,
                detail: format!("expected boolean 0 or 1, got {other}"),
            }),
        }
    }

    pub fn read_u16(&mut self) -> Result<u16, ProtocolError> {
        let b = self.read_exact(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn read_u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.read_exact(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_i32(&mut self) -> Result<i32, ProtocolError> {
        let b = self.read_exact(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_u64(&mut self) -> Result<u64, ProtocolError> {
        let b = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn read_bytes_u32(
        &mut self,
        field: &'static str,
        max_len: usize,
    ) -> Result<Vec<u8>, ProtocolError> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return Err(ProtocolError::LimitExceeded {
                field,
                len,
                max: max_len,
            });
        }
        Ok(self.read_exact(len)?.to_vec())
    }

    pub fn read_str_u16(
        &mut self,
        field: &'static str,
        max_len: usize,
    ) -> Result<String, ProtocolError> {
        let len = usize::from(self.read_u16()?);
        if len > max_len {
            return Err(ProtocolError::LimitExceeded {
                field,
                len,
                max: max_len,
            });
        }
        let slice = self.read_exact(len)?;
        std::str::from_utf8(slice)
            .map(ToOwned::to_owned)
            .map_err(|_| ProtocolError::InvalidUtf8)
    }

    pub fn read_str_u32(
        &mut self,
        field: &'static str,
        max_len: usize,
    ) -> Result<String, ProtocolError> {
        let bytes = self.read_bytes_u32(field, max_len)?;
        String::from_utf8(bytes).map_err(|_| ProtocolError::InvalidUtf8)
    }

    pub fn read_opt_str_u16(
        &mut self,
        field: &'static str,
        max_len: usize,
    ) -> Result<Option<String>, ProtocolError> {
        if self.read_bool(field)? {
            Ok(Some(self.read_str_u16(field, max_len)?))
        } else {
            Ok(None)
        }
    }
}
