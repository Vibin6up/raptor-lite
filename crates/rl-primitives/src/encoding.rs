//! Wire encoding: Bitcoin-style CompactSize varint plus the `Encodable` /
//! `Decodable` traits every consensus type in this crate implements.
//!
//! P2P framing (magic, 12-byte command, u32 length, 4-byte checksum, payload —
//! spec 10-p2p-messages) sits one layer up in `rl-p2p`; this module owns the
//! body encoding only. All multi-byte integers are little-endian, matching
//! Core's `ser_writable/ser_read`.

use std::fmt;

/// Errors from decoding a wire buffer.
///
/// Library code must return these rather than panic (AGENTS.md rule 5): a
/// truncated or malformed peer buffer is data, not a bug.
#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The buffer ran out before the value was complete.
    Truncated {
        /// Number of bytes the value needs at this position.
        needed: usize,
        /// Bytes actually left in the buffer.
        available: usize,
    },
    /// A length-prefixed byte string is not valid UTF-8.
    Utf8(String),
    /// A value failed a format check (bad hex, bad base58, bad prefix, …).
    Invalid(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Truncated { needed, available } => write!(
                f,
                "truncated buffer: needed {needed} byte(s), {available} available"
            ),
            DecodeError::Utf8(msg) => write!(f, "invalid UTF-8: {msg}"),
            DecodeError::Invalid(msg) => write!(f, "invalid value: {msg}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Errors from encoding.
///
/// In-tree encoding never fails today (appending to a `Vec<u8>`); the trait
/// carries `Result` so a future fallible sink (fixed-size buffers, fuzzing)
/// does not change the API.
#[derive(Debug)]
pub struct EncodeError(String);

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for EncodeError {}

/// Serialises consensus values into a growable byte buffer.
#[derive(Debug, Default)]
pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    /// An empty encoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append `v` as a 1-byte little-endian value.
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    /// Append `v` as 2 bytes, little-endian.
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Append `v` as 4 bytes, little-endian.
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Append `v` as 8 bytes, little-endian.
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Append a signed 32-bit value (two's complement, little-endian).
    pub fn i32(&mut self, v: i32) {
        self.u32(v as u32);
    }

    /// Append a signed 64-bit value (two's complement, little-endian).
    pub fn i64(&mut self, v: i64) {
        self.u64(v as u64);
    }

    /// Append `v` with a varint length prefix (`VarBytes`).
    pub fn var_bytes(&mut self, v: &[u8]) {
        write_varint(v.len() as u64, &mut self.buf);
        self.buf.extend_from_slice(v);
    }

    /// Append raw bytes with no length prefix (fixed-size types like hashes).
    pub(crate) fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Finish and take the encoded bytes.
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Reads consensus values out of a buffer at an advancing position.
#[derive(Debug)]
pub struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    /// Start decoding `input` from offset 0.
    pub fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    /// Number of bytes left to read.
    pub fn remaining(&self) -> usize {
        self.input.len() - self.pos
    }

    /// Whether the buffer is fully consumed.
    pub fn is_finished(&self) -> bool {
        self.remaining() == 0
    }

    /// Read exactly `n` bytes, or [`DecodeError::Truncated`].
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.remaining() {
            return Err(DecodeError::Truncated {
                needed: n,
                available: self.remaining(),
            });
        }
        let out = &self.input[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    /// Read `n` bytes into a fresh array of exactly that size.
    pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let b = self.bytes(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(b);
        Ok(out)
    }

    /// Read a varint length prefix followed by that many bytes (owned copy).
    pub fn var_bytes(&mut self) -> Result<Vec<u8>, DecodeError> {
        let n = read_varint(self)? as usize;
        Ok(self.bytes(n)?.to_vec())
    }

    /// Read a single byte.
    pub fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.fixed::<1>()?[0])
    }

    /// Read 2 bytes, little-endian.
    pub fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.fixed::<2>()?))
    }

    /// Read 4 bytes, little-endian.
    pub fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.fixed::<4>()?))
    }

    /// Read 8 bytes, little-endian.
    pub fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.fixed::<8>()?))
    }

    /// Read a signed 32-bit value.
    pub fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(self.u32()? as i32)
    }

    /// Read a signed 64-bit value.
    pub fn i64(&mut self) -> Result<i64, DecodeError> {
        Ok(self.u64()? as i64)
    }
}

/// Serialisable consensus values. Implemented for every public type in the
/// crate; the wire layout documented on each type is the contract.
pub trait Encodable {
    /// Append the wire representation of `self` to `e`.
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError>;
}

/// Decodable consensus values. Implementations must fail (not panic) on
/// truncated or malformed input (AGENTS.md rule 5).
pub trait Decodable: Sized {
    /// Read one value from `d`, advancing its position.
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError>;
}

/// Write `v` as a CompactSize varint:
///
/// | range | encoding |
/// |---|---|
/// | `0x00..=0x7F` | the value itself (1 byte) |
/// | `0x80..=0xFFFF` | `0xFD` + 2-byte LE |
/// | `0x10000..=0xFFFFFFFF` | `0xFE` + 4-byte LE |
/// | above | `0xFF` + 8-byte LE |
pub fn write_varint(v: u64, out: &mut Vec<u8>) {
    if v < 0x80 {
        out.push(v as u8);
    } else if v <= 0xFFFF {
        out.push(0xFD);
        out.extend_from_slice(&(v as u16).to_le_bytes());
    } else if v <= 0xFFFFFFFF {
        out.push(0xFE);
        out.extend_from_slice(&(v as u32).to_le_bytes());
    } else {
        out.push(0xFF);
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// Read a CompactSize varint. Returns the value and leaves the decoder after
/// it. Encodings must be minimal, like Core's `ReadCompactSize`: the body
/// must carry the form's minimum value (`0x80` for `0xFD`, `0x10000` for
/// `0xFE`, `0x100000000` for `0xFF`); the max is guaranteed by the body width.
pub fn read_varint(d: &mut Decoder) -> Result<u64, DecodeError> {
    let first = d.u8()?;
    if first < 0x80 {
        Ok(first as u64)
    } else {
        let (n, cap, min) = match first {
            0xFD => (2u32, 0xFFFF_u64, 0x80),
            0xFE => (4, 0xFFFFFFFF, 0x1_0000),
            0xFF => (8, u64::MAX, 0x1_0000_0000),
            // 0x80..=0xFE are not valid prefixes (they must carry the
            // alternative encodings' minimum values); Core would reject.
            p => {
                return Err(DecodeError::Invalid(format!(
                    "invalid varint prefix 0x{p:02x} (expected 0x00..=0x7F, 0xFD, 0xFE or 0xFF)"
                )));
            }
        };
        let b = d.bytes(n as usize)?;
        let mut words = [0u8; 8];
        words[..n as usize].copy_from_slice(b);
        let v = u64::from_le_bytes(words);
        if v > cap || v < min {
            return Err(DecodeError::Invalid(format!(
                "varint prefix 0x{first:02x} inconsistent with body {v} (need {min}..={cap})"
            )));
        }
        Ok(v)
    }
}

// --- primitive impls -------------------------------------------------------

impl Encodable for u8 {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u8(*self);
        Ok(())
    }
}

impl Decodable for u8 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.u8()
    }
}

impl Encodable for u16 {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u16(*self);
        Ok(())
    }
}

impl Decodable for u16 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.u16()
    }
}

impl Encodable for u32 {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(*self);
        Ok(())
    }
}

impl Decodable for u32 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.u32()
    }
}

impl Encodable for u64 {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u64(*self);
        Ok(())
    }
}

impl Decodable for u64 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.u64()
    }
}

impl Encodable for i32 {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.i32(*self);
        Ok(())
    }
}

impl Decodable for i32 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.i32()
    }
}

impl Encodable for i64 {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.i64(*self);
        Ok(())
    }
}

impl Decodable for i64 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.i64()
    }
}

impl Encodable for bool {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u8(u8::from(*self));
        Ok(())
    }
}

impl Decodable for bool {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let b = d.u8()?;
        match b {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(DecodeError::Invalid(format!(
                "bool encoded as {other} (expected 0 or 1)"
            ))),
        }
    }
}

impl<const N: usize> Encodable for [u8; N] {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.buf.extend_from_slice(self);
        Ok(())
    }
}

impl<const N: usize> Decodable for [u8; N] {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.fixed()
    }
}

impl Encodable for Vec<u8> {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.var_bytes(self);
        Ok(())
    }
}

impl Decodable for Vec<u8> {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        d.var_bytes()
    }
}

impl Encodable for String {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.var_bytes(self.as_bytes());
        Ok(())
    }
}

impl Decodable for String {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let b = d.var_bytes()?;
        String::from_utf8(b).map_err(|e| DecodeError::Utf8(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_exact_layout() {
        let mut e = Encoder::new();
        write_varint(0, &mut e.buf);
        write_varint(1, &mut e.buf);
        write_varint(0x7F, &mut e.buf);
        write_varint(0x80, &mut e.buf);
        write_varint(0x7FFF, &mut e.buf);
        write_varint(0x8000, &mut e.buf);
        write_varint(0xFFFF, &mut e.buf);
        write_varint(0x10000, &mut e.buf);
        write_varint(0xFFFFFFFF, &mut e.buf);
        write_varint(0x100000000, &mut e.buf);
        write_varint(u64::MAX, &mut e.buf);
        assert_eq!(
            e.finish(),
            vec![
                // 0
                0x00, // 1
                0x01, // 0x7F — largest 1-byte
                0x7F, // 0x80 — smallest 2-byte
                0xFD, 0x80, 0x00, // 0x7FFF
                0xFD, 0xFF, 0x7F, // 0x8000
                0xFD, 0x00, 0x80, // 0xFFFF — largest 2-byte
                0xFD, 0xFF, 0xFF, // 0x10000 — smallest 4-byte
                0xFE, 0x00, 0x00, 0x01, 0x00, // 0xFFFFFFFF — largest 4-byte
                0xFE, 0xFF, 0xFF, 0xFF, 0xFF, // 0x100000000 — smallest 8-byte
                0xFF, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, // u64::MAX
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ]
        );
    }

    #[test]
    fn varint_roundtrip_boundaries() {
        for v in [
            0u64,
            1,
            0x7F,
            0x80,
            0xFFFF,
            0x1_0000,
            0xFFFF_FFFF,
            0x1_0000_0000,
            u64::MAX,
        ] {
            let mut e = Encoder::new();
            write_varint(v, &mut e.buf);
            let bytes = e.finish();
            let mut d = Decoder::new(&bytes);
            assert_eq!(read_varint(&mut d).unwrap(), v, "roundtrip {v}");
            assert!(d.is_finished());
        }
    }

    #[test]
    fn varint_rejects_bogus_prefixes() {
        for prefix in [0x80u8, 0xC0, 0xFC] {
            let raw = [prefix];
            let mut d = Decoder::new(&raw);
            assert_eq!(
                read_varint(&mut d),
                Err(DecodeError::Invalid(format!(
                    "invalid varint prefix 0x{prefix:02x} (expected 0x00..=0x7F, 0xFD, 0xFE or 0xFF)"
                )))
            );
        }
    }

    #[test]
    fn varint_rejects_prefix_body_mismatch() {
        // Non-minimal encodings are rejected (Core's ReadCompactSize): the
        // 0xFD form is only valid for values >= 0x80, but body [0x05, 0x00]
        // encodes 5.
        let mut d = Decoder::new(&[0xFD, 0x05, 0x00]);
        assert!(matches!(read_varint(&mut d), Err(DecodeError::Invalid(_))));
        // 0xFE form is only valid for values >= 0x10000; this body encodes 0.
        let mut d = Decoder::new(&[0xFE, 0x00, 0x00, 0x00, 0x00]);
        assert!(matches!(read_varint(&mut d), Err(DecodeError::Invalid(_))));
    }

    #[test]
    fn truncation_errors_carry_counts() {
        let mut d = Decoder::new(&[0x01]);
        assert_eq!(
            d.bytes(4),
            Err(DecodeError::Truncated {
                needed: 4,
                available: 1
            })
        );
        let mut d = Decoder::new(&[]);
        assert_eq!(
            d.u16(),
            Err(DecodeError::Truncated {
                needed: 2,
                available: 0
            })
        );
        // 0xFF prefix with a short body.
        let mut d = Decoder::new(&[0xFF, 0x01, 0x02]);
        assert_eq!(
            read_varint(&mut d),
            Err(DecodeError::Truncated {
                needed: 8,
                available: 2
            })
        );
    }

    #[test]
    fn integer_endianness() {
        let mut e = Encoder::new();
        0x0102u16.encode(&mut e).unwrap();
        0x01020304u32.encode(&mut e).unwrap();
        0x0102030405060708u64.encode(&mut e).unwrap();
        (-1i32).encode(&mut e).unwrap();
        (-2i64).encode(&mut e).unwrap();
        assert_eq!(
            e.finish(),
            vec![
                0x02, 0x01, 0x04, 0x03, 0x02, 0x01, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01,
                0xFF, 0xFF, 0xFF, 0xFF, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ]
        );
    }

    #[test]
    fn var_bytes_and_string_roundtrip() {
        let mut e = Encoder::new();
        b"hello".to_vec().encode(&mut e).unwrap();
        "héllo".to_string().encode(&mut e).unwrap();
        let bytes = e.finish();
        let mut d = Decoder::new(&bytes);
        assert_eq!(
            Vec::<u8>::decode(&mut d).unwrap(),
            vec![b'h', b'e', b'l', b'l', b'o']
        );
        assert_eq!(String::decode(&mut d).unwrap(), "héllo");
        assert!(d.is_finished());
    }

    #[test]
    fn string_rejects_non_utf8() {
        // var_bytes: length 2, bytes FF FE — not UTF-8.
        let raw = [0x02u8, 0xFF, 0xFE];
        let mut d = Decoder::new(&raw);
        assert!(matches!(String::decode(&mut d), Err(DecodeError::Utf8(_))));
    }

    #[test]
    fn fixed_array_roundtrip() {
        let mut e = Encoder::new();
        [0u8, 1, 2, 3].encode(&mut e).unwrap();
        let bytes = e.finish();
        let mut d = Decoder::new(&bytes);
        assert_eq!(<[u8; 4]>::decode(&mut d).unwrap(), [0, 1, 2, 3]);
    }

    #[test]
    fn bool_roundtrip_and_reject() {
        let mut e = Encoder::new();
        true.encode(&mut e).unwrap();
        false.encode(&mut e).unwrap();
        let bytes = e.finish();
        let mut d = Decoder::new(&bytes);
        assert!(bool::decode(&mut d).unwrap());
        assert!(!bool::decode(&mut d).unwrap());
        let mut d = Decoder::new(&[0x02]);
        assert!(matches!(bool::decode(&mut d), Err(DecodeError::Invalid(_))));
    }
}
