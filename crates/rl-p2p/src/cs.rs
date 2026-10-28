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
pub(crate) fn read_compact_size(d: &mut Decoder) -> Result<u64, DecodeError> {
    let first = d.u8()?;
    if first < 0xFD {
        Ok(first as u64)
    } else if first == 0xFD {
        Ok(d.u16()? as u64)
    } else if first == 0xFE {
        Ok(d.u32()? as u64)
    } else {
        Ok(d.u64()?)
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
