//! Session messages: `version`/`verack`, `addr`/`getaddr`, `ping`/`pong`,
//! `reject` (Core `CNetMsgVersion`, `CAddress`, `CRejectMessage`).

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};
use rl_primitives::hash::Hash256;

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

/// One `addr` entry, 28 bytes (Core `CAddress` without version fields):
/// u32 timestamp + u64 services + [`CService`].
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

/// `version` payload (Raptoreum Core `CNetMsgVersion`):
/// i32 version, u64 services, i64 timestamp, `addrMe`, `addrFrom`,
/// u64 nonce, varstr subVersion (≤ [`MAX_SUBVERSION_LENGTH`]),
/// i32 startingHeight, u8 relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// Protocol version (e.g. 70220 for current Raptoreum).
    pub version: i32,
    /// Service bits we offer.
    pub services: u64,
    /// Current unix time.
    pub timestamp: i64,
    /// Our own address.
    pub addr_me: Address,
    /// The peer's address as we see it.
    pub addr_from: Address,
    /// Random nonce for loopback detection.
    pub nonce: u64,
    /// Client sub-version string (UTF-8, ≤ 256 bytes).
    pub sub_version: String,
    /// Our current best block height.
    pub starting_height: i32,
    /// Whether we ask the peer to relay transactions.
    pub relay: bool,
}

impl Encodable for Version {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.i32(self.version);
        e.u64(self.services);
        e.i64(self.timestamp);
        self.addr_me.encode(e)?;
        self.addr_from.encode(e)?;
        e.u64(self.nonce);
        e.var_bytes(self.sub_version.as_bytes());
        e.i32(self.starting_height);
        e.u8(u8::from(self.relay));
        Ok(())
    }
}

impl Decodable for Version {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = d.i32()?;
        let services = d.u64()?;
        let timestamp = d.i64()?;
        let addr_me = Address::decode(d)?;
        let addr_from = Address::decode(d)?;
        let nonce = d.u64()?;
        let sub_version_bytes = d.var_bytes()?;
        if sub_version_bytes.len() > MAX_SUBVERSION_LENGTH {
            return Err(DecodeError::Invalid(format!(
                "subversion is {} bytes, max is {MAX_SUBVERSION_LENGTH}",
                sub_version_bytes.len()
            )));
        }
        let sub_version =
            String::from_utf8(sub_version_bytes).map_err(|e| DecodeError::Utf8(e.to_string()))?;
        let starting_height = d.i32()?;
        let relay = d.u8()? != 0;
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
        })
    }
}

/// `reject` payload (Core `CRejectMessage`):
/// varstr message, varstr reason, 32-byte hash, varstr subReason, u32 data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reject {
    /// The rejected command name.
    pub message: String,
    /// Top-level rejection reason (`reject_…`).
    pub reason: String,
    /// Hash of the rejected object (all zeros when not applicable).
    pub hash: Hash256,
    /// Human-readable detail line.
    pub sub_reason: String,
    /// Rejection code.
    pub data: u32,
}

fn read_utf8(d: &mut Decoder) -> Result<String, DecodeError> {
    let b = d.var_bytes()?;
    String::from_utf8(b).map_err(|e| DecodeError::Utf8(e.to_string()))
}

impl Encodable for Reject {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.var_bytes(self.message.as_bytes());
        e.var_bytes(self.reason.as_bytes());
        for &b in self.hash.as_bytes() {
            e.u8(b);
        }
        e.var_bytes(self.sub_reason.as_bytes());
        e.u32(self.data);
        Ok(())
    }
}

impl Decodable for Reject {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let message = read_utf8(d)?;
        let reason = read_utf8(d)?;
        let hash = Hash256::from_stored(d.fixed::<32>()?);
        let sub_reason = read_utf8(d)?;
        let data = d.u32()?;
        Ok(Self {
            message,
            reason,
            hash,
            sub_reason,
            data,
        })
    }
}
