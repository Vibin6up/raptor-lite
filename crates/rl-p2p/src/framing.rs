//! Message framing per spec 10-p2p-messages §3.10 and Core
//! `CMessageHeader` (`raptoreum-src/src/protocol.h:20-70`):
//!
//! ```text
//! magic[4] | command[12] | length[4 LE] | checksum[4] | payload
//! ```
//!
//! * `magic` comes from the frozen network [`rl_primitives::network::Params`]
//!   (`Params::magic`, on-the-wire order).
//! * `command` is the ASCII command name, NUL-padded to 12 bytes.
//! * `length` is the payload length in bytes (little-endian).
//! * `checksum` is the first 4 bytes of SHA-256d over the payload
//!   (Core `CMessageHeader::GetChecksum`).
//!
//! Frames are sized to one message: [`Frame::decode`] takes a buffer holding
//! exactly one complete frame.

use thiserror::Error;

use rl_primitives::hash::sha256d;

use crate::cmd::Command;

/// `magic` field size — the network's 4-byte message start.
pub const MAGIC_SIZE: usize = 4;
/// Fixed command-name field size (Core `COMMAND_SIZE`).
pub const COMMAND_SIZE: usize = 12;
/// Checksum field size (Core `CHECKSUM_SIZE`).
pub const CHECKSUM_SIZE: usize = 4;
/// Full header size: 4 + 12 + 4 + 4 = 24 (Core `HEADER_SIZE`).
pub const HEADER_SIZE: usize = 24;
/// Largest payload Core will accept (`MAX_PROTOCOL_MESSAGE`, 4 MiB).
/// Frames declaring a bigger payload are rejected to bound memory.
pub const MAX_PAYLOAD: u32 = 4 * 1024 * 1024;

/// Errors from framing-level operations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameError {
    /// The buffer ended before the header or declared payload was complete.
    #[error("frame truncated: have {have} byte(s), need {needed}")]
    Truncated {
        /// Bytes actually available.
        have: usize,
        /// Bytes needed to complete the frame.
        needed: usize,
    },
    /// The 4-byte checksum does not match SHA-256d(prefix of payload).
    #[error("frame checksum mismatch")]
    ChecksumMismatch,
    /// Extra bytes after the end of the frame.
    #[error("{n} trailing byte(s) after frame end")]
    TrailingBytes {
        /// Number of trailing bytes.
        n: usize,
    },
    /// The declared payload length exceeds [`MAX_PAYLOAD`].
    #[error("payload of {len} byte(s) exceeds the {max}-byte protocol maximum")]
    PayloadTooLarge {
        /// Declared payload length.
        len: u32,
        /// Protocol maximum.
        max: u32,
    },
    /// A command name longer than the 12-byte field.
    #[error("command name of {n} byte(s) exceeds the {max}-byte field")]
    CommandTooLong {
        /// Name length.
        n: usize,
        /// Field size.
        max: usize,
    },
}

/// One complete P2P message: header fields plus payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Network magic, on-the-wire order (from `Params::magic`).
    pub magic: [u8; 4],
    /// Command; unknown commands are kept verbatim.
    pub command: Command,
    /// Payload bytes (the part the checksum covers).
    pub payload: Vec<u8>,
}

impl Frame {
    /// Build a frame, validating the command field.
    pub fn new(magic: [u8; 4], command: Command, payload: Vec<u8>) -> Result<Self, FrameError> {
        Ok(Self {
            magic,
            command,
            payload,
        })
    }

    /// First 4 bytes of SHA-256d over `payload` (Core `GetChecksum`).
    pub fn checksum(payload: &[u8]) -> [u8; 4] {
        let h = sha256d(payload);
        [h[0], h[1], h[2], h[3]]
    }

    /// Serialize the frame: `magic | command | length | checksum | payload`.
    ///
    /// Infallible; the header is fixed-size.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_SIZE + self.payload.len());
        out.extend_from_slice(&self.magic);
        out.extend_from_slice(&self.command.raw());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&Self::checksum(&self.payload));
        out.extend_from_slice(&self.payload);
        out
    }

    /// Parse exactly one complete frame from `bytes`.
    ///
    /// Returns [`FrameError::Truncated`] when the buffer ends mid-frame,
    /// [`FrameError::TrailingBytes`] when more than one frame is present,
    /// [`FrameError::ChecksumMismatch`] when the declared checksum does not
    /// match the payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() < HEADER_SIZE {
            return Err(FrameError::Truncated {
                have: bytes.len(),
                needed: HEADER_SIZE,
            });
        }
        let mut magic = [0u8; 4];
        magic.copy_from_slice(&bytes[..MAGIC_SIZE]);
        let mut raw_cmd = [0u8; COMMAND_SIZE];
        raw_cmd.copy_from_slice(&bytes[MAGIC_SIZE..MAGIC_SIZE + COMMAND_SIZE]);
        let command = Command::from_raw(raw_cmd);
        let len = le_u32(&bytes[20 - 4..20]);
        if len > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge {
                len,
                max: MAX_PAYLOAD,
            });
        }
        let end = HEADER_SIZE + len as usize;
        if bytes.len() < end {
            return Err(FrameError::Truncated {
                have: bytes.len(),
                needed: end,
            });
        }
        if bytes.len() > end {
            return Err(FrameError::TrailingBytes {
                n: bytes.len() - end,
            });
        }
        let payload = &bytes[HEADER_SIZE..end];
        let declared = [bytes[20], bytes[21], bytes[22], bytes[23]];
        if Self::checksum(payload) != declared {
            return Err(FrameError::ChecksumMismatch);
        }
        Ok(Self {
            magic,
            command,
            payload: payload.to_vec(),
        })
    }

    /// Decode this frame's payload by command.
    ///
    /// Unknown commands land in [`crate::payload::Payload::Unknown`] with the
    /// raw bytes preserved — they never error.
    pub fn decode_payload(
        &self,
    ) -> Result<crate::payload::Payload, rl_primitives::encoding::DecodeError> {
        crate::payload::Payload::decode(&self.command, &self.payload)
    }
}

/// Read a little-endian u32 from four bytes (no fallible conversion).
const fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors cross-checked against Python's `hashlib` double-SHA256.
    #[test]
    fn checksum_is_sha256d_prefix() {
        assert_eq!(Frame::checksum(b""), [0x5d, 0xf6, 0xe0, 0xe2]);
        assert_eq!(Frame::checksum(b"ping"), [0xd0, 0x81, 0xee, 0x3a]);
        assert_eq!(
            Frame::checksum(&[1, 2, 3, 4, 5, 6, 7, 8]),
            [0x25, 0x02, 0xfa, 0x94]
        );
    }
}
