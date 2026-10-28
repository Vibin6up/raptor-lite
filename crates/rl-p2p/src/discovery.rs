//! Peer-discovery and BIP35/BIP36 messages (spec 10).

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};
use rl_primitives::hash::Hash256;

use crate::cs::{read_compact_size, write_compact_size};
use crate::pmt::PartialMerkleTree;

/// Upper bound on per-message list counts (bounds memory against a hostile
/// peer).
const MAX_COUNT: u64 = 100_000;

/// A service address. 24 bytes on the wire (no version byte, unlike the
/// 25-byte CService form used by `addr`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub services: u64,
    pub ip: [u8; 16],
    /// Port, big-endian.
    pub port: u16,
}

impl Encodable for Address {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u64(self.services);
        for &b in &self.ip {
            e.u8(b);
        }
        for &b in &self.port.to_be_bytes() {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for Address {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            services: d.u64()?,
            ip: d.fixed::<16>()?,
            port: u16::from_be_bytes([d.u8()?, d.u8()?]),
        })
    }
}

/// Inventory / getdata data types. Values follow Core's `GetDataMsg` enum
/// (`src/protocol.h:405` at 458a0693) — NOT Bitcoin's old `INV_*` numbers:
/// e.g. `clsig` is 29 and `spork` is 6 (spec 10 §3.11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum InvType {
    Undefined = 0,
    Tx = 1,
    Block = 2,
    /// BIP37; occurs in `getdata` only.
    FilteredBlock = 3,
    Spork = 6,
    Dstx = 16,
    GovernanceObject = 17,
    GovernanceObjectVote = 18,
    /// BIP152; `getdata` only.
    CmpctBlock = 20,
    QuorumFinalCommitment = 21,
    QuorumContrib = 23,
    QuorumComplaint = 24,
    QuorumJustification = 25,
    QuorumPrematureCommitment = 26,
    QuorumRecoveredSig = 28,
    Clsig = 29,
    /// Legacy InstantSend; decode only.
    IsLock = 30,
    IsdLock = 31,
    /// Any other value; preserved verbatim on encode.
    Unknown(u32),
}

impl InvType {
    /// Wire value of this type (inverse of [`InvType::from_u32`]).
    fn wire(self) -> u32 {
        match self {
            Self::Undefined => 0,
            Self::Tx => 1,
            Self::Block => 2,
            Self::FilteredBlock => 3,
            Self::Spork => 6,
            Self::Dstx => 16,
            Self::GovernanceObject => 17,
            Self::GovernanceObjectVote => 18,
            Self::CmpctBlock => 20,
            Self::QuorumFinalCommitment => 21,
            Self::QuorumContrib => 23,
            Self::QuorumComplaint => 24,
            Self::QuorumJustification => 25,
            Self::QuorumPrematureCommitment => 26,
            Self::QuorumRecoveredSig => 28,
            Self::Clsig => 29,
            Self::IsLock => 30,
            Self::IsdLock => 31,
            Self::Unknown(v) => v,
        }
    }

    /// Parse from the wire value.
    pub fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::Undefined,
            1 => Self::Tx,
            2 => Self::Block,
            3 => Self::FilteredBlock,
            6 => Self::Spork,
            16 => Self::Dstx,
            17 => Self::GovernanceObject,
            18 => Self::GovernanceObjectVote,
            20 => Self::CmpctBlock,
            21 => Self::QuorumFinalCommitment,
            23 => Self::QuorumContrib,
            24 => Self::QuorumComplaint,
            25 => Self::QuorumJustification,
            26 => Self::QuorumPrematureCommitment,
            28 => Self::QuorumRecoveredSig,
            29 => Self::Clsig,
            30 => Self::IsLock,
            31 => Self::IsdLock,
            other => Self::Unknown(other),
        }
    }
}

/// One `inv` vector entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inv {
    pub inv_type: InvType,
    pub hash: Hash256,
}

impl Encodable for Inv {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.inv_type.wire());
        for &b in self.hash.as_bytes() {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for Inv {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            inv_type: InvType::from_u32(d.u32()?),
            hash: Hash256::from_stored(d.fixed::<32>()?),
        })
    }
}

/// `inv` payload: a compact-size count followed by entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvList(pub Vec<Inv>);

impl Encodable for InvList {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        write_compact_size(e, self.0.len() as u64)?;
        for i in &self.0 {
            i.encode(e)?;
        }
        Ok(())
    }
}

impl Decodable for InvList {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n = read_compact_size(d)?;
        if n > MAX_COUNT {
            return Err(DecodeError::Invalid(format!("inv count {n} exceeds bound")));
        }
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            out.push(Inv::decode(d)?);
        }
        Ok(Self(out))
    }
}

/// `getheaders` payload: `startHeight u32 | locator (cs * uint256) | hashStop
/// (32, or all-zeros)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GetHeaders {
    pub start_height: u32,
    pub block_locator: Vec<Hash256>,
    pub hash_stop: Hash256,
}

impl Encodable for GetHeaders {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.start_height);
        write_compact_size(e, self.block_locator.len() as u64)?;
        for h in &self.block_locator {
            for &b in h.as_bytes() {
                e.u8(b);
            }
        }
        for &b in self.hash_stop.as_bytes() {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for GetHeaders {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let start_height = d.u32()?;
        let n = read_compact_size(d)?;
        if n > MAX_COUNT {
            return Err(DecodeError::Invalid(format!(
                "locator count {n} exceeds bound"
            )));
        }
        let mut locator = Vec::with_capacity(n as usize);
        for _ in 0..n {
            locator.push(Hash256::from_stored(d.fixed::<32>()?));
        }
        let hash_stop = Hash256::from_stored(d.fixed::<32>()?);
        Ok(Self {
            start_height,
            block_locator: locator,
            hash_stop,
        })
    }
}

/// `getblocks` payload: `startHeight u32 | locator (cs * uint256) | hashStop
/// (32)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GetBlocks {
    pub start_height: u32,
    pub block_locator: Vec<Hash256>,
    pub hash_stop: Hash256,
}

impl Encodable for GetBlocks {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.start_height);
        write_compact_size(e, self.block_locator.len() as u64)?;
        for h in &self.block_locator {
            for &b in h.as_bytes() {
                e.u8(b);
            }
        }
        for &b in self.hash_stop.as_bytes() {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for GetBlocks {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let start_height = d.u32()?;
        let n = read_compact_size(d)?;
        if n > MAX_COUNT {
            return Err(DecodeError::Invalid(format!(
                "locator count {n} exceeds bound"
            )));
        }
        let mut locator = Vec::with_capacity(n as usize);
        for _ in 0..n {
            locator.push(Hash256::from_stored(d.fixed::<32>()?));
        }
        let hash_stop = Hash256::from_stored(d.fixed::<32>()?);
        Ok(Self {
            start_height,
            block_locator: locator,
            hash_stop,
        })
    }
}

/// `filterload` (BIP36) payload: `data cs-bytes | nHashFuncs u32 | nTweak u32`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterLoad {
    pub data: Vec<u8>,
    pub n_hash_funcs: u32,
    pub n_tweak: u32,
}

impl Encodable for FilterLoad {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.var_bytes(&self.data);
        e.u32(self.n_hash_funcs);
        e.u32(self.n_tweak);
        Ok(())
    }
}

impl Decodable for FilterLoad {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let data = d.var_bytes()?;
        let n_hash_funcs = d.u32()?;
        let n_tweak = d.u32()?;
        Ok(Self {
            data,
            n_hash_funcs,
            n_tweak,
        })
    }
}

/// `filteradd` (BIP36) payload: a compact-size count of `cs`-prefixed items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterAdd {
    /// Raw items as received (each is a compact-size length + bytes on the
    /// wire).
    pub items: Vec<Vec<u8>>,
}

impl Encodable for FilterAdd {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        write_compact_size(e, self.items.len() as u64)?;
        for item in &self.items {
            e.var_bytes(item);
        }
        Ok(())
    }
}

impl Decodable for FilterAdd {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n = read_compact_size(d)?;
        if n > MAX_COUNT {
            return Err(DecodeError::Invalid(format!(
                "filteradd item count {n} exceeds bound"
            )));
        }
        let mut items = Vec::with_capacity(n as usize);
        for _ in 0..n {
            items.push(d.var_bytes()?);
        }
        Ok(Self { items })
    }
}

/// `filterclear` (BIP36): empty payload; clears the peer's bloom filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilterClear;

impl Encodable for FilterClear {
    fn encode(&self, _e: &mut Encoder) -> Result<(), EncodeError> {
        Ok(())
    }
}

impl Decodable for FilterClear {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self)
    }
}

/// `merkleblock` (BIP37) payload (Core `CMerkleBlock`):
/// `blockHeader 80 | totalTransactions u32 | partial merkle tree |
/// matchedTxIds (cs * 32)`. The PMT uses the crate-local bytes-only codec
/// (see [`crate::pmt`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MerkleBlock {
    /// 80-byte block header (version 4 | prevHash 32 | merkleRoot 32 | time 4
    /// | bits 4 | nonce 4).
    pub header: [u8; 80],
    pub total_transactions: u32,
    /// Partial merkle tree between the header and the matched tx ids.
    pub mtree: PartialMerkleTree,
    /// Transactions matched by the peer's bloom filter, in traversal order.
    pub matched_txids: Vec<Hash256>,
}

impl Encodable for MerkleBlock {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        for &b in &self.header {
            e.u8(b);
        }
        e.u32(self.total_transactions);
        self.mtree.encode(e)?;
        write_compact_size(e, self.matched_txids.len() as u64)?;
        for h in &self.matched_txids {
            for &b in h.as_bytes() {
                e.u8(b);
            }
        }
        Ok(())
    }
}

impl Decodable for MerkleBlock {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let header = d.fixed::<80>()?;
        let total_transactions = d.u32()?;
        let mtree = PartialMerkleTree::decode(d)?;
        let n = read_compact_size(d)?;
        if n > MAX_COUNT {
            return Err(DecodeError::Invalid(format!(
                "matched txid count {n} exceeds bound"
            )));
        }
        let mut matched_txids = Vec::with_capacity(n as usize);
        for _ in 0..n {
            matched_txids.push(Hash256::from_stored(d.fixed::<32>()?));
        }
        Ok(Self {
            header,
            total_transactions,
            mtree,
            matched_txids,
        })
    }
}
