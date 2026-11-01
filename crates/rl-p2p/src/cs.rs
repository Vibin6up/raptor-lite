//! Core's compact-size integer codec.
//!
//! Byte-exact with Raptoreum Core's `ReadCompactSize`/`WriteCompactSize`
//! (`raptoreum-src/src/serialize.h`) and with the frozen `rl-primitives`
//! helpers:
//!
//! ```text
//! n < 0xFD          -> 1 byte (n)
//! n <= 0xFFFF       -> 0xFD + u16 LE
//! n <= 0xFFFF_FFFF  -> 0xFE + u32 LE
//! otherwise         -> 0xFF + u64 LE
//! ```
//!
//! The 1-byte limit is `0xFD` (253), NOT `0x80`: a bare count byte of 252 or
//! less is taken as-is, while 253/254/255 are discriminators.

use rl_primitives::encoding::{DecodeError, Decoder, EncodeError, Encoder};

/// Read one compact-size number (Core `ReadCompactSize`).
///
/// Rejects non-canonical widened forms the way Core throws on them (and the
/// way [`rl_primitives::merkle`]'s `read_csize` and rl-primitives' `tx`
/// reader do): a widened body must carry that form's minimum value
/// (253 / 0x10000 / 0x100000000). Fuzz-found in P1-G (crash
/// `878e4c0f…`, `getaddr` payload `0xFD 00 00`): a lenient read of a
/// `0xFD`-form zero re-encodes as one byte, so every `read_vec` count would
/// break byte-exact round trips.
pub(crate) fn read_compact_size(d: &mut Decoder) -> Result<u64, DecodeError> {
    let first = d.u8()?;
    match first {
        0..=252 => Ok(first as u64),
        0xFD => {
            let v = d.u16()? as u64;
            if v < 253 {
                return Err(DecodeError::Invalid(format!(
                    "non-canonical compact size: 0xFD form with value {v}"
                )));
            }
            Ok(v)
        }
        0xFE => {
            let v = d.u32()? as u64;
            if v < 0x10000 {
                return Err(DecodeError::Invalid(format!(
                    "non-canonical compact size: 0xFE form with value {v}"
                )));
            }
            Ok(v)
        }
        0xFF => {
            let v = d.u64()?;
            if v < 0x100000000 {
                return Err(DecodeError::Invalid(format!(
                    "non-canonical compact size: 0xFF form with value {v}"
                )));
            }
            Ok(v)
        }
    }
}

/// Write one compact-size number (Core `WriteCompactSize`).
pub(crate) fn write_compact_size(e: &mut Encoder, n: u64) -> Result<(), EncodeError> {
    if n < 0xFD {
        e.u8(n as u8);
    } else if n <= 0xFFFF {
        e.u8(0xFD);
        e.u16(n as u16);
    } else if n <= 0xFFFF_FFFF {
        e.u8(0xFE);
        e.u32(n as u32);
    } else {
        e.u8(0xFF);
        e.u64(n);
    }
    Ok(())
}

/// Write `v` with a canonical compact-size length prefix — the Core
/// `vector<T>` / `CBloomFilter::vData` wire form: `WriteCompactSize(len)`
/// followed by the raw bytes.
///
/// Deliberately NOT [`Encoder::var_bytes`]: `rl_primitives::write_varint`
/// (frozen, P0-06) ends its 1-byte form at `0x7F`, so lengths 128..=252 go
/// out as a non-canonical `0xFD xx 00` that Core's `ReadCompactSize` rejects
/// (the P3-A4-4C pass-2 `filterload` died on exactly this).
pub fn write_cs_bytes(e: &mut Encoder, v: &[u8]) {
    // Every `Encoder` write is infallible, so this `Result` is always `Ok`.
    let _ = write_compact_size(e, v.len() as u64);
    for &b in v {
        e.u8(b);
    }
}

/// Read a compact-size-length-prefixed byte slice (inverse of
/// [`write_cs_bytes`]). Rejects non-canonical prefixes the way Core throws
/// on them (see [`read_compact_size`]).
pub fn read_cs_bytes(d: &mut Decoder) -> Result<Vec<u8>, DecodeError> {
    let n = read_compact_size(d)? as usize;
    Ok(d.bytes(n)?.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-canonical widened forms must be rejected (fuzz-found crash
    /// `878e4c0f…`: `getaddr` payload count `0xFD 00 00` re-encoded as one
    /// byte), while each form's minimum value is accepted.
    #[test]
    fn compact_size_rejects_non_canonical_forms() {
        // The exact fuzz-crash class: 0xFD form carrying zero.
        assert!(read_compact_size(&mut Decoder::new(&[0xFD, 0x00, 0x00])).is_err());
        assert!(read_compact_size(&mut Decoder::new(&[0xFE, 0x00, 0x00, 0x00, 0x00])).is_err());
        assert!(read_compact_size(&mut Decoder::new(&[0xFF, 0, 0, 0, 0, 0, 0, 0, 0])).is_err());
        // 0xFE form carrying 0xFFFF (< 0x10000), 0xFF form carrying 0xFFFFFFFF (< 0x100000000).
        assert!(read_compact_size(&mut Decoder::new(&[0xFE, 0xFF, 0xFF, 0x00, 0x00])).is_err());
        assert!(
            read_compact_size(&mut Decoder::new(&[
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0
            ]))
            .is_err()
        );
        // Each form's minimum value round-trips.
        assert_eq!(
            read_compact_size(&mut Decoder::new(&[0xFD, 0xFD, 0x00])).unwrap(),
            253
        );
        assert_eq!(
            read_compact_size(&mut Decoder::new(&[0xFE, 0x00, 0x00, 0x01, 0x00])).unwrap(),
            0x1_0000
        );
        assert_eq!(
            read_compact_size(&mut Decoder::new(&[
                0xFF, 0x00, 0x00, 0x00, 0x00, 0x01, 0, 0, 0
            ]))
            .unwrap(),
            0x1_0000_0000
        );
    }

    /// Literal-byte wire pinning for [`write_cs_bytes`]/[`read_cs_bytes`]:
    /// the 1-byte form extends to `0xFC` (252). A round trip would NOT catch
    /// the `rl_primitives::write_varint` `0x7F` boundary bug (both sides share
    /// it) — pin the literal bytes instead.
    #[test]
    fn cs_bytes_pin_literal_wire_form() {
        // 200 bytes: 1-byte form `0xC8` (200 <= 252).
        let mut e = Encoder::new();
        write_cs_bytes(&mut e, &[0xAA; 200]);
        let b = e.finish();
        assert_eq!(b[0], 0xC8);
        assert_eq!(b.len(), 201);

        // 300 bytes: widened `0xFD` form.
        let mut e = Encoder::new();
        write_cs_bytes(&mut e, &[0xBB; 300]);
        let b = e.finish();
        assert_eq!(&b[0..3], &[0xFD, 0x2C, 0x01]);
        assert_eq!(b.len(), 303);

        // Boundary: 252 stays 1 byte, 253 widens.
        let mut e = Encoder::new();
        write_cs_bytes(&mut e, &[0xCC; 252]);
        assert_eq!(e.finish()[0], 0xFC);
        let mut e = Encoder::new();
        write_cs_bytes(&mut e, &[0xCC; 253]);
        assert_eq!(&e.finish()[0..3], &[0xFD, 0xFD, 0x00]);

        // Literal decodes of the canonical forms.
        let mut p = vec![0xC8];
        p.extend_from_slice(&[0xAA; 200]);
        assert_eq!(read_cs_bytes(&mut Decoder::new(&p)).unwrap().len(), 200);
        let mut p = vec![0xFD, 0x2C, 0x01];
        p.extend_from_slice(&[0xBB; 300]);
        assert_eq!(read_cs_bytes(&mut Decoder::new(&p)).unwrap().len(), 300);

        // The non-canonical `0xFD` form carrying 200 must be rejected.
        let mut p = vec![0xFD, 0xC8, 0x00];
        p.extend_from_slice(&[0xAA; 200]);
        assert!(read_cs_bytes(&mut Decoder::new(&p)).is_err());
    }
}
