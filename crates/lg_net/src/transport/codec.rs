//! Byte- and bit-level readers/writers for building and parsing packets.
//!
//! This is public on purpose: the replication layer reuses it to encode snapshots and
//! inputs. Everything here follows two rules that matter for network code:
//!
//! 1. **Never panic on input.** A packet can contain anything (a bug, a fuzzer, an
//!    attacker). Every read returns `Result`, and running past the end is an error, not a
//!    crash.
//! 2. **Bounded memory.** Writers have a hard byte limit (normally the packet size), and
//!    readers only ever hand out slices of the buffer they were given. A length field in a
//!    packet can say "1 GB follows" but we never allocate based on it: we check it against
//!    the bytes that are actually there.
//!
//! All multi-byte integers are **little-endian**. ("Network byte order" is big-endian by
//! tradition, but both ends are our own code and every CPU we target is little-endian, so
//! LE is free.)
//!
//! Two flavours:
//! - [`ByteWriter`] / [`ByteReader`]: whole bytes. Used for packet headers.
//! - [`BitWriter`] / [`BitReader`]: individual bits, e.g. a bool in 1 bit or a position
//!   quantized to 18 bits. Useful for snapshots where every byte counts.

use std::fmt;

/// Error from reading or writing with this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecError {
    /// A read wanted more bytes/bits than the buffer has left (truncated or malformed data).
    UnexpectedEnd,
    /// A write would grow the buffer beyond its limit.
    Overflow,
    /// A value read from the wire is outside its valid range (e.g. an unknown enum tag).
    InvalidValue,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::UnexpectedEnd => write!(f, "unexpected end of data"),
            CodecError::Overflow => write!(f, "write exceeds buffer limit"),
            CodecError::InvalidValue => write!(f, "invalid value on the wire"),
        }
    }
}

impl std::error::Error for CodecError {}

pub type CodecResult<T> = Result<T, CodecError>;

// ---------------------------------------------------------------------------------------
// Bytes
// ---------------------------------------------------------------------------------------

/// Appends little-endian values to a `Vec<u8>` that may never exceed `limit` bytes.
#[derive(Debug, Clone)]
pub struct ByteWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl ByteWriter {
    /// A writer that refuses to grow past `limit` bytes. The memory is reserved up front so
    /// writing never reallocates.
    pub fn with_limit(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit),
            limit,
        }
    }

    /// Bytes written so far.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// How many more bytes fit.
    pub fn remaining(&self) -> usize {
        self.limit - self.buf.len()
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    /// Append raw bytes. All-or-nothing: on `Overflow` nothing is written.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> CodecResult<()> {
        if bytes.len() > self.remaining() {
            return Err(CodecError::Overflow);
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    pub fn write_u8(&mut self, v: u8) -> CodecResult<()> {
        self.write_bytes(&[v])
    }

    pub fn write_u16(&mut self, v: u16) -> CodecResult<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    pub fn write_u32(&mut self, v: u32) -> CodecResult<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    pub fn write_u64(&mut self, v: u64) -> CodecResult<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    pub fn write_f32(&mut self, v: f32) -> CodecResult<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    /// Append `n` zero bytes (used to pad handshake packets, see `packet.rs`).
    pub fn write_zeros(&mut self, n: usize) -> CodecResult<()> {
        if n > self.remaining() {
            return Err(CodecError::Overflow);
        }
        self.buf.resize(self.buf.len() + n, 0);
        Ok(())
    }

    /// Overwrite a `u16` at an earlier position (for "write a length now, fill it in
    /// later"). `pos + 2` must be within what was already written.
    pub fn patch_u16(&mut self, pos: usize, v: u16) -> CodecResult<()> {
        let dst = self
            .buf
            .get_mut(pos..pos + 2)
            .ok_or(CodecError::Overflow)?;
        dst.copy_from_slice(&v.to_le_bytes());
        Ok(())
    }
}

/// Reads little-endian values from a borrowed slice. Never reads past the end.
#[derive(Debug, Clone)]
pub struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bytes not read yet.
    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Bytes consumed so far.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Borrow the next `n` bytes. This is how "length-prefixed" data is read safely: the
    /// length came from the wire, so it is checked against what is really there and we
    /// return a slice (no allocation sized by an untrusted number).
    pub fn read_bytes(&mut self, n: usize) -> CodecResult<&'a [u8]> {
        if n > self.remaining() {
            return Err(CodecError::UnexpectedEnd);
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    /// Everything not read yet.
    pub fn read_rest(&mut self) -> &'a [u8] {
        let out = &self.data[self.pos..];
        self.pos = self.data.len();
        out
    }

    fn read_array<const N: usize>(&mut self) -> CodecResult<[u8; N]> {
        let bytes = self.read_bytes(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(bytes);
        Ok(out)
    }

    pub fn read_u8(&mut self) -> CodecResult<u8> {
        Ok(self.read_array::<1>()?[0])
    }

    pub fn read_u16(&mut self) -> CodecResult<u16> {
        Ok(u16::from_le_bytes(self.read_array()?))
    }

    pub fn read_u32(&mut self) -> CodecResult<u32> {
        Ok(u32::from_le_bytes(self.read_array()?))
    }

    pub fn read_u64(&mut self) -> CodecResult<u64> {
        Ok(u64::from_le_bytes(self.read_array()?))
    }

    pub fn read_f32(&mut self) -> CodecResult<f32> {
        Ok(f32::from_le_bytes(self.read_array()?))
    }
}

// ---------------------------------------------------------------------------------------
// Bits
// ---------------------------------------------------------------------------------------

/// Packs values using an exact number of bits each, least significant bit first.
///
/// Example: a health value 0..=100 needs 7 bits, not 8; a "is crouching" flag needs 1 bit.
/// Over a snapshot with 16 players this adds up.
#[derive(Debug, Clone)]
pub struct BitWriter {
    buf: Vec<u8>,
    /// Total bits written.
    bits: usize,
    limit_bytes: usize,
}

impl BitWriter {
    pub fn with_limit(limit_bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit_bytes),
            bits: 0,
            limit_bytes,
        }
    }

    /// Bits written so far.
    pub fn bits_written(&self) -> usize {
        self.bits
    }

    /// Bytes the output occupies (bits rounded up).
    pub fn byte_len(&self) -> usize {
        self.bits.div_ceil(8)
    }

    /// Write the low `count` bits of `value` (`count` in 0..=32). Bits above `count` in
    /// `value` are ignored.
    pub fn write_bits(&mut self, value: u32, count: u32) -> CodecResult<()> {
        if count > 32 {
            return Err(CodecError::InvalidValue);
        }
        if (self.bits + count as usize).div_ceil(8) > self.limit_bytes {
            return Err(CodecError::Overflow);
        }
        for i in 0..count {
            let bit = (value >> i) & 1;
            let byte = self.bits / 8;
            if byte == self.buf.len() {
                self.buf.push(0);
            }
            self.buf[byte] |= (bit as u8) << (self.bits % 8);
            self.bits += 1;
        }
        Ok(())
    }

    pub fn write_bool(&mut self, v: bool) -> CodecResult<()> {
        self.write_bits(v as u32, 1)
    }

    pub fn write_u64(&mut self, v: u64) -> CodecResult<()> {
        self.write_bits(v as u32, 32)?;
        self.write_bits((v >> 32) as u32, 32)
    }

    /// Lossy-compress `v` (clamped to `[min, max]`) into `bits` bits (1..=32). The error is
    /// at most `(max - min) / (2^bits - 1) / 2`. Decode with [`BitReader::read_quantized`]
    /// using the same `min`, `max`, `bits`.
    pub fn write_quantized(&mut self, v: f32, min: f32, max: f32, bits: u32) -> CodecResult<()> {
        if bits == 0 || bits > 32 || max <= min {
            return Err(CodecError::InvalidValue);
        }
        let steps = (u64::from(u32::MAX) >> (32 - bits)) as f64;
        let t = ((v.clamp(min, max) - min) as f64) / ((max - min) as f64);
        // NaN clamps to NaN; `as u32` turns NaN into 0, which is fine (no panic).
        let q = (t * steps).round() as u32;
        self.write_bits(q, bits)
    }

    /// The written bytes (last byte zero-padded).
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Reads values written by [`BitWriter`].
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub fn bits_remaining(&self) -> usize {
        self.data.len() * 8 - self.bit_pos
    }

    pub fn read_bits(&mut self, count: u32) -> CodecResult<u32> {
        if count > 32 {
            return Err(CodecError::InvalidValue);
        }
        if count as usize > self.bits_remaining() {
            return Err(CodecError::UnexpectedEnd);
        }
        let mut out = 0u32;
        for i in 0..count {
            let byte = self.data[self.bit_pos / 8];
            let bit = (byte >> (self.bit_pos % 8)) & 1;
            out |= u32::from(bit) << i;
            self.bit_pos += 1;
        }
        Ok(out)
    }

    pub fn read_bool(&mut self) -> CodecResult<bool> {
        Ok(self.read_bits(1)? == 1)
    }

    pub fn read_u64(&mut self) -> CodecResult<u64> {
        let lo = self.read_bits(32)? as u64;
        let hi = self.read_bits(32)? as u64;
        Ok(lo | (hi << 32))
    }

    pub fn read_quantized(&mut self, min: f32, max: f32, bits: u32) -> CodecResult<f32> {
        if bits == 0 || bits > 32 || max <= min {
            return Err(CodecError::InvalidValue);
        }
        let steps = (u64::from(u32::MAX) >> (32 - bits)) as f64;
        let q = self.read_bits(bits)? as f64;
        Ok((min as f64 + (q / steps) * (max - min) as f64) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_roundtrip() {
        let mut w = ByteWriter::with_limit(64);
        w.write_u8(7).unwrap();
        w.write_u16(0xBEEF).unwrap();
        w.write_u32(0xDEAD_BEEF).unwrap();
        w.write_u64(u64::MAX - 3).unwrap();
        w.write_f32(1.5).unwrap();
        w.write_bytes(b"hi").unwrap();
        let bytes = w.into_vec();
        let mut r = ByteReader::new(&bytes);
        assert_eq!(r.read_u8().unwrap(), 7);
        assert_eq!(r.read_u16().unwrap(), 0xBEEF);
        assert_eq!(r.read_u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(r.read_u64().unwrap(), u64::MAX - 3);
        assert_eq!(r.read_f32().unwrap(), 1.5);
        assert_eq!(r.read_bytes(2).unwrap(), b"hi");
        assert!(r.is_empty());
        assert_eq!(r.read_u8(), Err(CodecError::UnexpectedEnd));
    }

    #[test]
    fn writer_limit_and_reader_bounds() {
        let mut w = ByteWriter::with_limit(3);
        w.write_u16(1).unwrap();
        assert_eq!(w.write_u16(2), Err(CodecError::Overflow));
        assert_eq!(w.len(), 2, "failed write must not partially write");
        let mut r = ByteReader::new(&[1, 2, 3]);
        assert_eq!(r.read_bytes(usize::MAX), Err(CodecError::UnexpectedEnd));
        assert_eq!(r.read_u32(), Err(CodecError::UnexpectedEnd));
        assert_eq!(r.read_u16().unwrap(), 0x0201);
    }

    #[test]
    fn bits_roundtrip() {
        let mut w = BitWriter::with_limit(32);
        w.write_bool(true).unwrap();
        w.write_bits(100, 7).unwrap();
        w.write_bits(0xFFFF_FFFF, 32).unwrap();
        w.write_u64(0x0123_4567_89AB_CDEF).unwrap();
        w.write_quantized(12.34, -100.0, 100.0, 16).unwrap();
        assert_eq!(w.bits_written(), 1 + 7 + 32 + 64 + 16);
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        assert!(r.read_bool().unwrap());
        assert_eq!(r.read_bits(7).unwrap(), 100);
        assert_eq!(r.read_bits(32).unwrap(), 0xFFFF_FFFF);
        assert_eq!(r.read_u64().unwrap(), 0x0123_4567_89AB_CDEF);
        let q = r.read_quantized(-100.0, 100.0, 16).unwrap();
        assert!((q - 12.34).abs() < 200.0 / 65535.0);
        // Only padding bits are left (fewer than 8).
        assert!(r.bits_remaining() < 8);
        assert_eq!(r.read_bits(8), Err(CodecError::UnexpectedEnd));
    }

    #[test]
    fn bit_writer_limit() {
        let mut w = BitWriter::with_limit(1);
        w.write_bits(0, 8).unwrap();
        assert_eq!(w.write_bool(true), Err(CodecError::Overflow));
        assert_eq!(w.write_bits(0, 33), Err(CodecError::InvalidValue));
    }
}
