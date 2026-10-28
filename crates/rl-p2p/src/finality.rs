//! LLMQ finality messages (spec 09): `clsig` and `islock`/`isdlock`.

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::OutPoint;

use crate::cs::{read_compact_size, write_compact_size};

/// Upper bound on inputs in one lock message (bounds memory against a hostile
/// peer; far above any real transaction).
const MAX_INPUTS: u64 = 1_000_000;

/// `clsig` (chain-lock signature) payload (Core `CChainLockSignature`,
/// `raptoreum-src/src/llmq/quorums_chainlocks.h:55`):
/// `height i32 | blockHash 32 | sig 96` (132 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clsig {
    /// Height, signed on the wire.
    pub height: i32,
    /// Locked block hash, stored byte order.
    pub block_hash: Hash256,
    /// BLS quorum signature.
    pub signature: [u8; 96],
}

impl Encodable for Clsig {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.i32(self.height);
        for &b in self.block_hash.as_bytes() {
            e.u8(b);
        }
        for &b in &self.signature {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for Clsig {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let height = d.i32()?;
        let block_hash = Hash256::from_stored(d.fixed::<32>()?);
        let signature = d.fixed::<96>()?;
        Ok(Self {
            height,
            block_hash,
            signature,
        })
    }
}

/// Legacy `islock` payload (Core `CIsLock`): `inputs (cs * OutPoint) | txid 32
/// | sig 96`. This form carries **no version byte** and no cycle hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsLock {
    pub inputs: Vec<OutPoint>,
    pub txid: Hash256,
    pub signature: [u8; 96],
}

impl Encodable for IsLock {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        write_compact_size(e, self.inputs.len() as u64)?;
        for o in &self.inputs {
            o.encode(e)?;
        }
        for &b in self.txid.as_bytes() {
            e.u8(b);
        }
        for &b in &self.signature {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for IsLock {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n = read_compact_size(d)?;
        if n > MAX_INPUTS {
            return Err(DecodeError::Invalid(format!(
                "islock input count {n} exceeds bound"
            )));
        }
        let mut inputs = Vec::with_capacity(n as usize);
        for _ in 0..n {
            inputs.push(OutPoint::decode(d)?);
        }
        let txid = Hash256::from_stored(d.fixed::<32>()?);
        let signature = d.fixed::<96>()?;
        Ok(Self {
            inputs,
            txid,
            signature,
        })
    }
}

/// Deterministic `isdlock` payload (Core `CInstantSendLock`,
/// `raptoreum-src/src/llmq/quorums_instantsend.h:42`):
/// `version u8 | inputs (cs * OutPoint) | txid 32 | cycleHash 32 | sig 96`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsdLock {
    /// Wire `nVersion` byte (non-zero for deterministic locks).
    pub version: u8,
    pub inputs: Vec<OutPoint>,
    pub txid: Hash256,
    pub cycle_hash: Hash256,
    pub signature: [u8; 96],
}

impl Encodable for IsdLock {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u8(self.version);
        write_compact_size(e, self.inputs.len() as u64)?;
        for o in &self.inputs {
            o.encode(e)?;
        }
        for &b in self.txid.as_bytes() {
            e.u8(b);
        }
        for &b in self.cycle_hash.as_bytes() {
            e.u8(b);
        }
        for &b in &self.signature {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for IsdLock {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = d.u8()?;
        let n = read_compact_size(d)?;
        if n > MAX_INPUTS {
            return Err(DecodeError::Invalid(format!(
                "isdlock input count {n} exceeds bound"
            )));
        }
        let mut inputs = Vec::with_capacity(n as usize);
        for _ in 0..n {
            inputs.push(OutPoint::decode(d)?);
        }
        let txid = Hash256::from_stored(d.fixed::<32>()?);
        let cycle_hash = Hash256::from_stored(d.fixed::<32>()?);
        let signature = d.fixed::<96>()?;
        Ok(Self {
            version,
            inputs,
            txid,
            cycle_hash,
            signature,
        })
    }
}

/// Versioned InstantSend lock carried by `islock`/`isdlock` frames.
///
/// The two commands carry different wire forms (Core `CIsLock` has no
/// version byte; `CInstantSendLock` starts with `nVersion`), so decoding is
/// driven by the command name in [`crate::payload::Payload::decode`]; this
/// enum only selects which form to encode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IsLockPayload {
    /// Legacy form (`islock`): no version byte.
    IsLock(IsLock),
    /// Deterministic form (`isdlock`): leading version byte.
    IsdLock(IsdLock),
}

impl Encodable for IsLockPayload {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        match self {
            IsLockPayload::IsLock(l) => l.encode(e),
            IsLockPayload::IsdLock(l) => l.encode(e),
        }
    }
}
