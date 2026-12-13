//! A tiny byte writer/reader for replication messages (private to this module).
//!
//! Why hand-rolled instead of serde + bincode? Network messages are *hostile input*: every
//! read must be bounds-checked and every count must be capped before we allocate for it.
//! A 60-line reader where every method returns `Result` makes that obvious, and it gives
//! us exact control over the bytes (varints, zigzag) that make snapshots small.
//!
//! Everything is little-endian. Two variable-length encodings are used:
//!
//! - **varint** (LEB128): 7 bits of payload per byte, high bit = "more bytes follow".
//!   Small numbers (most ids, counts, deltas) take 1 byte instead of 4.
//! - **zigzag**: maps signed to unsigned so small *magnitudes* are small numbers:
//!   0, -1, 1, -2, 2, ... -> 0, 1, 2, 3, 4, ... Without it, -1 would be 0xFFFF_FFFF and
//!   take 5 varint bytes.

use lg_math::Vec3;

use super::DecodeError;

/// Appends encoded values to a `Vec<u8>`.
#[derive(Debug, Default)]
pub(crate) struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub(crate) fn with_capacity(n: usize) -> Self {
        Self {
            buf: Vec::with_capacity(n),
        }
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub(crate) fn i8(&mut self, v: i8) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// The exact bit pattern: lossless, including -0.0 (NaN is rejected on decode).
    pub(crate) fn f32(&mut self, v: f32) {
        self.u32(v.to_bits());
    }

    pub(crate) fn vec3(&mut self, v: Vec3) {
        self.f32(v.x);
        self.f32(v.y);
        self.f32(v.z);
    }

    pub(crate) fn varint(&mut self, mut v: u32) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.buf.push(byte);
                return;
            }
            self.buf.push(byte | 0x80);
        }
    }

    pub(crate) fn zigzag(&mut self, v: i32) {
        // (v << 1) ^ (v >> 31): the arithmetic shift smears the sign bit over all bits.
        self.varint(((v << 1) ^ (v >> 31)) as u32);
    }
}

/// Reads values back, never panicking: every method checks bounds and returns
/// [`DecodeError`] on malformed input.
#[derive(Debug)]
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        let s = self.buf.get(self.pos..end).ok_or(DecodeError::Truncated)?;
        self.pos = end;
        Ok(s)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let s = self.take(N)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn i8(&mut self) -> Result<i8, DecodeError> {
        Ok(i8::from_le_bytes(self.array()?))
    }

    pub(crate) fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub(crate) fn i16(&mut self) -> Result<i16, DecodeError> {
        Ok(i16::from_le_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    /// A finite f32. NaN/infinity would poison the simulation, so they are rejected here,
    /// at the border, instead of being checked everywhere else.
    pub(crate) fn f32(&mut self) -> Result<f32, DecodeError> {
        let v = f32::from_bits(self.u32()?);
        if v.is_finite() {
            Ok(v)
        } else {
            Err(DecodeError::NonFinite)
        }
    }

    pub(crate) fn vec3(&mut self) -> Result<Vec3, DecodeError> {
        Ok(Vec3::new(self.f32()?, self.f32()?, self.f32()?))
    }

    pub(crate) fn varint(&mut self) -> Result<u32, DecodeError> {
        let mut v: u32 = 0;
        // A u32 needs at most 5 groups of 7 bits; the 5th may only use its low 4 bits.
        for i in 0..5 {
            let byte = self.u8()?;
            if i == 4 && byte & 0xf0 != 0 {
                return Err(DecodeError::BadVarint);
            }
            v |= u32::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(DecodeError::BadVarint)
    }

    pub(crate) fn zigzag(&mut self) -> Result<i32, DecodeError> {
        let u = self.varint()?;
        Ok(((u >> 1) as i32) ^ -((u & 1) as i32))
    }

    /// A count that must not exceed `max` (checked *before* the caller allocates).
    pub(crate) fn count(&mut self, max: usize, what: &'static str) -> Result<usize, DecodeError> {
        let n = self.varint()? as usize;
        if n > max {
            Err(DecodeError::TooMany { what, n, max })
        } else {
            Ok(n)
        }
    }

    /// Reject trailing garbage: a well-formed message is consumed exactly.
    pub(crate) fn finish(&self) -> Result<(), DecodeError> {
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes(self.buf.len() - self.pos))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_and_zigzag_round_trip() {
        let values = [0u32, 1, 127, 128, 300, 16_383, 16_384, u32::MAX];
        let mut w = Writer::default();
        for v in values {
            w.varint(v);
        }
        let signed = [0i32, -1, 1, -64, 64, i32::MIN, i32::MAX];
        for v in signed {
            w.zigzag(v);
        }
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        for v in values {
            assert_eq!(r.varint().unwrap(), v);
        }
        for v in signed {
            assert_eq!(r.zigzag().unwrap(), v);
        }
        r.finish().unwrap();
    }

    #[test]
    fn small_values_are_one_byte() {
        let mut w = Writer::default();
        w.zigzag(-63);
        w.zigzag(63);
        w.varint(127);
        assert_eq!(w.len(), 3);
    }

    #[test]
    fn rejects_overlong_varint() {
        assert_eq!(
            Reader::new(&[0xff; 6]).varint(),
            Err(DecodeError::BadVarint)
        );
        assert_eq!(
            Reader::new(&[0xff, 0xff, 0xff, 0xff, 0x1f]).varint(),
            Err(DecodeError::BadVarint)
        );
        assert_eq!(Reader::new(&[0x80]).varint(), Err(DecodeError::Truncated));
    }

    #[test]
    fn rejects_nan() {
        let mut w = Writer::default();
        w.u32(f32::NAN.to_bits());
        assert_eq!(
            Reader::new(&w.into_bytes()).f32(),
            Err(DecodeError::NonFinite)
        );
    }
}
