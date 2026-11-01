//! Session messages: `version`/`verack`, `addr`/`getaddr`, `ping`/`pong`,
//! `reject` (Core `CNetMsgVersion`, `CAddress`, `CRejectMessage`).

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};
use rl_primitives::hash::Hash256;

use crate::cs::{read_cs_bytes, write_cs_bytes};

/// Maximum peer sub-version length (Core `MAX_SUBVERSION_LENGTH`).
pub const MAX_SUBVERSION_LENGTH: usize = 256;

/// A service endpoint, 18 bytes on the wire (Core `CService`):
/// 16-byte IP address (IPv4-in-IPv6 form) + 16-bit port **big-endian**.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CService {
    /// 16-byte address, IPv4-mapped IPv6 form (`0000…ffff a.b.c.d`).
    pub ip: [u8; 16],
    /// Port; serialized big-endian on the wire.
    pub port: u16,
}

impl Encodable for CService {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        for &b in &self.ip {
            e.u8(b);
        }
        e.u8((self.port >> 8) as u8);
        e.u8((self.port & 0xFF) as u8);
        Ok(())
    }
}

impl Decodable for CService {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let ip = d.fixed::<16>()?;
        let hi = d.u8()?;
        let lo = d.u8()?;
        Ok(Self {
            ip,
            port: u16::from_be_bytes([hi, lo]),
        })
    }
}

/// One `addr` entry, 30 bytes on the wire (Core `CAddress`,
/// `protocol.h`): u32 nTime + u64 nServices + [`CService`] (18 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Address {
    /// First-seen unix timestamp.
    pub timestamp: u32,
    /// Service bits (`NODE_*`).
    pub services: u64,
    /// Endpoint.
    pub service: CService,
}

impl Encodable for Address {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.timestamp);
        e.u64(self.services);
        self.service.encode(e)?;
        Ok(())
    }
}

impl Decodable for Address {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            timestamp: d.u32()?,
            services: d.u64()?,
            service: CService::decode(d)?,
        })
    }
}

/// `version` payload (Raptoreum Core `CNetMsgVersion`; wire form per
/// `net_processing.cpp` — send in `PushNodeVersion`, receive in
/// `ProcessMessage`).
///
/// Mandatory head: `i32 version | u64 services | i64 timestamp |
/// CAddress addrMe` (30-byte address: the sender's own address).
///
/// After the first CAddress everything is optional, in Core's exact
/// receive order, each item behind its own `if (!vRecv.empty())`:
/// `CAddress addrFrom + u64 nonce` — one unit (Core reads both behind a
/// single check, pre-0.1 compat) — then varstr subVersion (≤
/// [`MAX_SUBVERSION_LENGTH`]), `i32 startingHeight`, `u8 relay`,
/// `uint256 mnAuthChallenge`, `bool m_smartnodeConnection`.
///
/// Core always sends all 11 fields, but accepts any prefix of the
/// optional chain on receive, so this codec encodes exactly what it
/// decoded: every frame form Core accepts round-trips byte-identically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// Protocol version (e.g. 70220 for current Raptoreum).
    pub version: i32,
    /// Service bits we offer.
    pub services: u64,
    /// Current unix time.
    pub timestamp: i64,
    /// The sender's own address (mandatory, first CAddress on the wire).
    pub addr_me: Address,
    /// The receiver's address as seen by the sender; present together
    /// with [`Self::nonce`] or absent with it (Core reads the pair as one
    /// unit).
    pub addr_from: Option<Address>,
    /// Random nonce for loopback detection; paired with
    /// [`Self::addr_from`].
    pub nonce: Option<u64>,
    /// Client sub-version string (UTF-8, ≤ 256 bytes).
    pub sub_version: Option<String>,
    /// Our current best block height.
    pub starting_height: Option<i32>,
    /// Whether we ask the peer to relay transactions.
    pub relay: Option<bool>,
    /// Smartnode-auth challenge the sender generated (32 bytes; Core
    /// `receivedMNAuthChallenge`).
    pub mn_auth_challenge: Option<Hash256>,
    /// The sender's smartnode-connection flag (1 byte; Core
    /// `m_smartnode_connection`).
    pub smartnode_connection: Option<bool>,
}

impl Encodable for Version {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.i32(self.version);
        e.u64(self.services);
        e.i64(self.timestamp);
        self.addr_me.encode(e)?;
        // Core reads `addrFrom` and `nonce` behind a single
        // `if (!vRecv.empty())`, so decode emits the two as one unit.
        // Encode writes each if present; a manually built half-pair (only
        // one side set) is not a frame form Core accepts and cannot
        // round-trip (decode fails mid-pair) — no silent corruption.
        if let Some(addr_from) = &self.addr_from {
            addr_from.encode(e)?;
        }
        if let Some(nonce) = self.nonce {
            e.u64(nonce);
        }
        if let Some(sub_version) = &self.sub_version {
            // Canonical compact size (1-byte form runs to 0xFC), matching
            // Core's `ReadCompactSize` (P3-A4-4D).
            write_cs_bytes(e, sub_version.as_bytes());
        }
        if let Some(starting_height) = self.starting_height {
            e.i32(starting_height);
        }
        if let Some(relay) = self.relay {
            e.u8(u8::from(relay));
        }
        if let Some(mn_auth_challenge) = self.mn_auth_challenge {
            for &b in mn_auth_challenge.as_bytes() {
                e.u8(b);
            }
        }
        if let Some(smartnode_connection) = self.smartnode_connection {
            e.u8(u8::from(smartnode_connection));
        }
        Ok(())
    }
}

impl Decodable for Version {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = d.i32()?;
        let services = d.u64()?;
        let timestamp = d.i64()?;
        let addr_me = Address::decode(d)?;
        // Everything after the first CAddress is optional in Core's
        // receive path; read each item only if bytes remain, in Core's
        // order. `addrFrom` and `nonce` share one presence check — a pair
        // (a frame ending mid-pair is malformed, as in Core).
        let (addr_from, nonce) = if d.is_finished() {
            (None, None)
        } else {
            let addr_from = Address::decode(d)?;
            let nonce = d.u64()?;
            (Some(addr_from), Some(nonce))
        };
        let sub_version = if d.is_finished() {
            None
        } else {
            let sub_version_bytes = read_cs_bytes(d)?;
            if sub_version_bytes.len() > MAX_SUBVERSION_LENGTH {
                return Err(DecodeError::Invalid(format!(
                    "subversion is {} bytes, max is {MAX_SUBVERSION_LENGTH}",
                    sub_version_bytes.len()
                )));
            }
            Some(
                String::from_utf8(sub_version_bytes)
                    .map_err(|e| DecodeError::Utf8(e.to_string()))?,
            )
        };
        let starting_height = if d.is_finished() {
            None
        } else {
            Some(d.i32()?)
        };
        let relay = if d.is_finished() {
            None
        } else {
            Some(d.u8()? != 0)
        };
        let mn_auth_challenge = if d.is_finished() {
            None
        } else {
            Some(Hash256::from_stored(d.fixed::<32>()?))
        };
        let smartnode_connection = if d.is_finished() {
            None
        } else {
            Some(d.u8()? != 0)
        };
        Ok(Self {
            version,
            services,
            timestamp,
            addr_me,
            addr_from,
            nonce,
            sub_version,
            starting_height,
            relay,
            mn_auth_challenge,
            smartnode_connection,
        })
    }
}

/// A `reject` message (BIP61). Wire form is the 3-argument
/// `Make(NetMsgType::REJECT, strCommand, code, reason)` used by every Core
/// send site (`net_processing.cpp` @458a069): the rejected command name, an
/// `int32` rejection code, and a human-readable reason. Raptoreum's reject
/// carries **no** object hash and **no** sub-reason — a wider codec misparses
/// every real frame (P3-W1 wire audit, real-bytes evidence in
/// `test-vectors/wire/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reject {
    /// The rejected command name (e.g. `"version"`, `"tx"`).
    pub message: String,
    /// Rejection code (Core `REJECT_*` in consensus/validation.h: 0x01 malformed,
    /// 0x10 invalid, 0x12 duplicate, …) — one byte on the wire.
    pub code: u8,
    /// Human-readable reason (Core truncates to MAX_REJECT_MESSAGE_LENGTH = 111).
    pub reason: String,
    /// Hash of the rejected tx/block — present exactly when `message` is
    /// `"tx"` or `"block"` (Core send sites net_processing.cpp:3264 / :3902
    /// append it; the reader at :2336 reads it in those two cases only).
    pub hash: Option<Hash256>,
}

fn read_utf8(d: &mut Decoder) -> Result<String, DecodeError> {
    let b = read_cs_bytes(d)?;
    String::from_utf8(b).map_err(|e| DecodeError::Utf8(e.to_string()))
}

impl Encodable for Reject {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        // Canonical compact size (P3-A4-4D): `var_bytes` switched form at
        // 0x80, Core at 0xFD — reasons of 128..=252 bytes would be
        // misframed either direction.
        write_cs_bytes(e, self.message.as_bytes());
        e.u8(self.code);
        write_cs_bytes(e, self.reason.as_bytes());
        if let Some(h) = &self.hash {
            h.encode(e)?;
        }
        Ok(())
    }
}

impl Decodable for Reject {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let message = read_utf8(d)?;
        let code = d.u8()?;
        let reason = read_utf8(d)?;
        let hash = match message.as_str() {
            "tx" | "block" => Some(Hash256::decode(d)?),
            _ => None,
        };
        Ok(Self {
            message,
            code,
            reason,
            hash,
        })
    }
}
