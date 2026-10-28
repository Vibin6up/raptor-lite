//! Wire command names (spec 10-p2p-messages, Core `protocol.cpp`).
//!
//! A command is the 12-byte NUL-padded field in the message header. It is
//! preserved losslessly so messages with commands raptor-lite does not
//! implement round-trip byte-identically ("politely ignore", spec 10 §3.10).

use crate::framing::FrameError;

/// A raw 12-byte command field from (or for) the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Command {
    raw: [u8; 12],
}

impl Command {
    /// Build from an ASCII name of at most 12 bytes, NUL-padding the rest.
    pub fn new(name: &str) -> Result<Self, FrameError> {
        if name.len() > 12 {
            return Err(FrameError::CommandTooLong {
                n: name.len(),
                max: 12,
            });
        }
        let mut raw = [0u8; 12];
        raw[..name.len()].copy_from_slice(name.as_bytes());
        Ok(Self { raw })
    }

    /// Wrap 12 raw wire bytes without validation (unknown commands).
    pub const fn from_raw(raw: [u8; 12]) -> Self {
        Self { raw }
    }

    /// The command name up to the first NUL byte.
    ///
    /// Returns `""` when the field is empty or not valid UTF-8; such frames
    /// are simply treated as unknown commands.
    pub fn as_str(&self) -> &str {
        let end = self
            .raw
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(crate::framing::COMMAND_SIZE);
        std::str::from_utf8(&self.raw[..end]).unwrap_or_default()
    }

    /// The full 12-byte field, for writing the header.
    pub const fn raw(&self) -> [u8; 12] {
        self.raw
    }

    /// True when the field carries no command (all NUL).
    pub fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }
}

/// Wire command names raptor-lite implements, mirroring Core
/// `getAllNetMessageTypes()` (see also spec 10 §3.10 message table).
///
/// Every other command a peer sends — including the Raptoreum LLMQ/DKG
/// traffic (`dsc`, `dsi`, `dsq`, …) — is not listed here and is therefore
/// passed through losslessly by [`crate::payload::Payload`].
pub mod names {
    /// Peer protocol handshake.
    pub const VERSION: &str = "version";
    /// Handshake acknowledgement (empty payload).
    pub const VERACK: &str = "verack";
    /// Known peers (timestamp/services/service triples).
    pub const ADDR: &str = "addr";
    /// Request the peer's addresses (empty payload).
    pub const GETADDR: &str = "getaddr";
    /// Keep-alive with a nonce.
    pub const PING: &str = "ping";
    /// Keep-alive reply with the echoed nonce.
    pub const PONG: &str = "pong";
    /// Rejection report for a failed message.
    pub const REJECT: &str = "reject";
    /// Inventory announcement.
    pub const INV: &str = "inv";
    /// Inventory request.
    pub const GETDATA: &str = "getdata";
    /// "I have these, you said you wanted them" negative response.
    pub const NOTFOUND: &str = "notfound";
    /// Block locator + stop hash, requests blocks.
    pub const GETBLOCKS: &str = "getblocks";
    /// Block locator + stop hash, requests headers.
    pub const GETHEADERS: &str = "getheaders";
    /// Batch of block headers.
    pub const HEADERS: &str = "headers";
    /// Switch to header-based block relay (empty payload).
    pub const SENDHEADERS: &str = "sendheaders";
    /// Request the peer's mempool (empty payload).
    pub const MEMPOOL: &str = "mempool";
    /// A transaction.
    pub const TX: &str = "tx";
    /// A merkle block.
    pub const MERKLEBLOCK: &str = "merkleblock";
    /// BIP37: load a bloom filter.
    pub const FILTERLOAD: &str = "filterload";
    /// BIP37: add data to the bloom filter.
    pub const FILTERADD: &str = "filteradd";
    /// BIP37: remove the bloom filter.
    pub const FILTERCLEAR: &str = "filterclear";
    /// Request the smartnode list diff for a base/tip pair.
    ///
    /// Note: Core spells the command `getmnlistd`, not `getmnlistdiff`
    /// (docs/spec/ERRATA.md).
    pub const GETMNLISTD: &str = "getmnlistd";
    /// Smartnode list diff (spec 08).
    pub const MNLISTDIFF: &str = "mnlistdiff";
    /// Request the active sporks (empty payload).
    pub const GETSPORKS: &str = "getsporks";
    /// A spork activation/update (spec 07).
    pub const SPORK: &str = "spork";
    /// ChainLock signature (spec 09).
    pub const CLSIG: &str = "clsig";
    /// Legacy InstantSend lock (nVersion 0).
    pub const ISLOCK: &str = "islock";
    /// Deterministic InstantSend lock (nVersion != 0).
    pub const ISDLOCK: &str = "isdlock";
}
