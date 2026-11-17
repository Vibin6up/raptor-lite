//! Smartnode list diff codec (spec 08): `mnlistdiff`.
//!
//! Wire layout (Raptoreum Core `CSimplifiedMNListDiff`,
//! `raptoreum-src/src/evo/simplifiedmns.h`):
//!
//! ```text
//! baseBlockHash 32 | blockHash 32 | cbTxMerkleTree (PMT) | cbTx (CTransaction) |
//! deletedMNs (cs * 32) | mnList (cs * 151-byte entry) |
//! deletedQuorums (cs * (u8 llmqType + 32 hash)) | newQuorums (cs * CFinalCommitment)
//! ```
//!
//! All hashes travel in stored byte order (JSON captures show them reversed).

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{TxIn, TxOut};

use crate::cs::{read_compact_size, write_compact_size};
use crate::pmt::PartialMerkleTree;

/// Upper bound on per-list counts in one `mnlistdiff` (bounds memory against a
/// hostile peer; far above any real list diff).
const MAX_LIST_COUNT: u64 = 1_000_000;

/// F21: minimum wire size of the elements a count prefix can name. A hostile
/// peer may send a maximal count with zero elements present, so every
/// pre-allocation is capped at `count.min(d.remaining() / MIN_*_BYTES)`: a
/// 4 MiB frame then reserves at most the frame itself, not hundreds of MB,
/// before the first `Truncated`. Decoding results are unchanged — the element
/// loop still runs `count` times and fails when the frame runs dry.
const MIN_HASH_BYTES: usize = 32;
const MIN_SML_ENTRY_BYTES: usize = 151; // proReg 32 + confHash 32 + service 16 + port 2 + pubKeyOp 48 + keyIdVoting 20 + isValid 1
const MIN_QUORUM_REF_BYTES: usize = 33; // llmqType 1 + quorumHash 32
// `CFinalCommitment` minimum wire size. v1: 309 (nVersion 2 + llmqType 1 +
// quorumHash 32 + signers 1 + validMembers 1 + pubKey 48 + vvecHash 32 +
// quorumSig 96 + membersSig 96). v2 (`CURRENT_VERSION = 2`) also carries
// `quorumUpdateVotes`, serialized with a mandatory 3-byte `{0,0}` null
// terminator (Core `quorums_commitment.h:58-61`,
// `quorums_parameters.h:515-522`) — real commitments are v2, hence 312.
const MIN_FINAL_COMMITMENT_BYTES: usize = 312;

/// F21: cap a count-prefixed pre-allocation at what the frame can hold.
///
/// A hostile peer may announce a maximal `count` with no elements present, so
/// the reservation is `count.min(remaining / min_elem)` rather than
/// `count`: a 4 MiB frame then reserves at most ~4 MiB (one frame of
/// elements), not hundreds of MB, before the first `Truncated`. Decoding
/// results are unchanged — the element loop still runs `count` times and
/// fails when the frame runs dry. `min_elem` is the element's minimum wire
/// size in bytes (>= 1); see the `MIN_*_BYTES` constants above.
pub(crate) fn bounded_capacity(count: u64, remaining: usize, min_elem: usize) -> usize {
    count.min((remaining as u64) / min_elem as u64) as usize
}

/// Coinbase transaction embedded in `mnlistdiff` (Core `CMutableTransaction`,
/// `raptoreum-src/src/primitives/transaction.h:281`).
///
/// Like the Core type, the 4-byte `n32bitVersion` combines `nVersion` (low
/// 16 bits) with `nType` (high 16 bits), and the `extra` payload is present
/// **only when `nVersion == 3 && nType != 0`**.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CbTx {
    /// Combined `nVersion | (nType << 16)`, wire u32 LE.
    pub n32bit_version: u32,
    /// Inputs (coinbase: a single dummy with its scriptSig).
    pub vin: Vec<TxIn>,
    /// Outputs.
    pub vout: Vec<TxOut>,
    /// Lock time.
    pub lock_time: u32,
    /// Extra payload; empty unless `version() == 3 && rtype() != 0`.
    pub extra: Vec<u8>,
}

impl CbTx {
    /// Transaction version (low 16 bits of `n32bit_version`).
    pub fn version(&self) -> u16 {
        self.n32bit_version as u16
    }
    /// Transaction type (high 16 bits of `n32bit_version`).
    pub fn rtype(&self) -> u16 {
        (self.n32bit_version >> 16) as u16
    }
}

impl Encodable for CbTx {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.n32bit_version);
        write_compact_size(e, self.vin.len() as u64)?;
        for o in &self.vin {
            o.encode(e)?;
        }
        write_compact_size(e, self.vout.len() as u64)?;
        for o in &self.vout {
            o.encode(e)?;
        }
        e.u32(self.lock_time);
        if self.version() == 3 && self.rtype() != 0 {
            write_compact_size(e, self.extra.len() as u64)?;
            for &b in &self.extra {
                e.u8(b);
            }
        }
        Ok(())
    }
}

impl Decodable for CbTx {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n32bit_version = d.u32()?;
        let n_vin = read_compact_size(d)?;
        if n_vin > MAX_LIST_COUNT {
            return Err(DecodeError::Invalid(format!(
                "vin count {n_vin} exceeds bound"
            )));
        }
        let vin: Vec<TxIn> = (0..n_vin)
            .map(|_| TxIn::decode(d))
            .collect::<Result<_, DecodeError>>()?;
        let n_vout = read_compact_size(d)?;
        if n_vout > MAX_LIST_COUNT {
            return Err(DecodeError::Invalid(format!(
                "vout count {n_vout} exceeds bound"
            )));
        }
        let vout: Vec<TxOut> = (0..n_vout)
            .map(|_| TxOut::decode(d))
            .collect::<Result<_, DecodeError>>()?;
        let lock_time = d.u32()?;
        let extra = if n32bit_version as u16 == 3 && (n32bit_version >> 16) as u16 != 0 {
            // Core `CTransaction` writes the extra payload with a
            // compact-size length — NOT the frozen 0x80 varint, which
            // rejects legitimate single-byte counts like 0xF2 (242).
            let n = read_compact_size(d)?;
            if n > MAX_LIST_COUNT {
                return Err(DecodeError::Invalid(format!(
                    "extra payload length {n} exceeds bound"
                )));
            }
            // F21: bound by the frame (elements are 1 byte each).
            let mut extra = Vec::with_capacity(bounded_capacity(n, d.remaining(), 1));
            for _ in 0..n {
                extra.push(d.u8()?);
            }
            extra
        } else {
            Vec::new()
        };
        Ok(Self {
            n32bit_version,
            vin,
            vout,
            lock_time,
            extra,
        })
    }
}

/// One smartnode-list entry (Core `CSimplifiedMNListEntry`). Fixed 151 bytes:
/// `proRegTxHash 32 | confirmedHash 32 | ip 16 | port u16 BE | pubKeyOperator 48
/// | keyIDVoting 20 | isValid u8`. The port is big-endian, unlike the rest of
/// the Raptoreum wire format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmlEntry {
    pub pro_reg_tx_hash: Hash256,
    pub confirmed_hash: Hash256,
    pub service: [u8; 16],
    /// Port, big-endian on the wire.
    pub port: u16,
    pub pub_key_operator: [u8; 48],
    pub key_id_voting: [u8; 20],
    pub is_valid: bool,
}

impl Encodable for SmlEntry {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        for &b in self.pro_reg_tx_hash.as_bytes() {
            e.u8(b);
        }
        for &b in self.confirmed_hash.as_bytes() {
            e.u8(b);
        }
        for &b in &self.service {
            e.u8(b);
        }
        for &b in &self.port.to_be_bytes() {
            e.u8(b);
        }
        for &b in &self.pub_key_operator {
            e.u8(b);
        }
        for &b in &self.key_id_voting {
            e.u8(b);
        }
        e.u8(self.is_valid as u8);
        Ok(())
    }
}

impl Decodable for SmlEntry {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            pro_reg_tx_hash: Hash256::from_stored(d.fixed::<32>()?),
            confirmed_hash: Hash256::from_stored(d.fixed::<32>()?),
            service: d.fixed::<16>()?,
            port: u16::from_be_bytes([d.u8()?, d.u8()?]),
            pub_key_operator: d.fixed::<48>()?,
            key_id_voting: d.fixed::<20>()?,
            // Strict 0/1 here (Core only ever writes 0 or 1, and a
            // non-canonical byte would break the byte-exact mnlistdiff
            // round-trip); the on-chain tx decoders keep `!= 0`.
            is_valid: bool::decode(d)?,
        })
    }
}

/// A quorum reference inside a list diff: `(llmqType u8, quorumHash 32)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumRef {
    pub llmq_type: u8,
    pub hash: Hash256,
}

impl Encodable for QuorumRef {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u8(self.llmq_type);
        for &b in self.hash.as_bytes() {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for QuorumRef {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            llmq_type: d.u8()?,
            hash: Hash256::from_stored(d.fixed::<32>()?),
        })
    }
}

/// Core `CDynBitSet`: `cs bitCount | ceil(bitCount / 8)` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicBitset {
    pub n_bits: u64,
    /// Trailing padding bits past `n_bits` are zero on the wire.
    pub bytes: Vec<u8>,
}

impl Encodable for DynamicBitset {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        write_compact_size(e, self.n_bits)?;
        for &b in &self.bytes {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for DynamicBitset {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n_bits = read_compact_size(d)?;
        if n_bits > MAX_LIST_COUNT * 8 {
            return Err(DecodeError::Invalid(format!(
                "DynBitSet with {n_bits} bits exceeds bound"
            )));
        }
        let n_bytes = n_bits.div_ceil(8);
        // F21: bound by the frame (elements are 1 byte each).
        let mut bytes = Vec::with_capacity(bounded_capacity(n_bytes, d.remaining(), 1));
        for _ in 0..n_bytes {
            bytes.push(d.u8()?);
        }
        // Core `CDynBitSet::Read` reads exactly `(n+7)/8` bytes verbatim;
        // trailing padding bits are preserved as-is (vectors confirm they
        // may be non-zero), so a byte-exact round-trip keeps them.
        Ok(Self { n_bits, bytes })
    }
}

/// One quorum update vote (Core `CQuorumUpdateVote`,
/// `raptoreum-src/src/evo/quorums_dkgs.h`): `(bit u8, votes u16 LE)`. The
/// `votes` field is a 16-bit count, not a bitset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuorumUpdateVote {
    pub bit: u8,
    pub votes: u16,
}

impl Encodable for QuorumUpdateVote {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u8(self.bit);
        e.u16(self.votes);
        Ok(())
    }
}

impl Decodable for QuorumUpdateVote {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            bit: d.u8()?,
            votes: d.u16()?,
        })
    }
}

/// A run of quorum update votes (`cs count * CQuorumUpdateVote`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumUpdateVoteVec(pub Vec<QuorumUpdateVote>);

impl Encodable for QuorumUpdateVoteVec {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        write_compact_size(e, self.0.len() as u64)?;
        for v in &self.0 {
            v.encode(e)?;
        }
        Ok(())
    }
}

impl Decodable for QuorumUpdateVoteVec {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n = read_compact_size(d)?;
        if n > MAX_LIST_COUNT {
            return Err(DecodeError::Invalid(format!(
                "vote count {n} exceeds bound"
            )));
        }
        // F21: bound by the frame (a vote is 3 bytes on the wire).
        let mut out = Vec::with_capacity(bounded_capacity(n, d.remaining(), 3));
        for _ in 0..n {
            out.push(QuorumUpdateVote::decode(d)?);
        }
        Ok(Self(out))
    }
}

/// Core `CFinalCommitment` (`raptoreum-src/src/llmq/quorums_commitment.h`).
///
/// ```text
/// nVersion u16 | llmqType u8 | quorumHash 32 | signers DynBitSet |
/// validMembers DynBitSet | [if nVersion > 1: (bit u8, votes u16 LE) pairs
/// closed by a (0,0) sentinel that IS on the wire] |
/// quorumPublicKey 48 | quorumVvecHash 32 | quorumSig 96 | membersSig 96
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinalCommitment {
    pub n_version: u16,
    pub llmq_type: u8,
    pub quorum_hash: Hash256,
    pub signers: DynamicBitset,
    pub valid_members: DynamicBitset,
    /// Vote pairs, v2+ only (the wire (0,0) sentinel is not stored).
    pub votes: Vec<QuorumUpdateVote>,
    pub quorum_public_key: [u8; 48],
    pub quorum_vvec_hash: Hash256,
    pub quorum_sig: [u8; 96],
    pub members_sig: [u8; 96],
}

impl Encodable for FinalCommitment {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u16(self.n_version);
        e.u8(self.llmq_type);
        for &b in self.quorum_hash.as_bytes() {
            e.u8(b);
        }
        self.signers.encode(e)?;
        self.valid_members.encode(e)?;
        if self.n_version > 1 {
            for v in &self.votes {
                v.encode(e)?;
            }
            // Sentinel that closes the vote list (present on the wire).
            e.u8(0);
            e.u16(0);
        }
        for &b in &self.quorum_public_key {
            e.u8(b);
        }
        for &b in self.quorum_vvec_hash.as_bytes() {
            e.u8(b);
        }
        for &b in &self.quorum_sig {
            e.u8(b);
        }
        for &b in &self.members_sig {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for FinalCommitment {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n_version = d.u16()?;
        let llmq_type = d.u8()?;
        let quorum_hash = Hash256::from_stored(d.fixed::<32>()?);
        let signers = DynamicBitset::decode(d)?;
        let valid_members = DynamicBitset::decode(d)?;
        let mut votes = Vec::new();
        if n_version > 1 {
            loop {
                let bit = d.u8()?;
                let nvotes = d.u16()?;
                if bit == 0 && nvotes == 0 {
                    break; // (0,0) sentinel, consumed, not stored
                }
                votes.push(QuorumUpdateVote { bit, votes: nvotes });
            }
        }
        let quorum_public_key = d.fixed::<48>()?;
        let quorum_vvec_hash = Hash256::from_stored(d.fixed::<32>()?);
        let quorum_sig = d.fixed::<96>()?;
        let members_sig = d.fixed::<96>()?;
        Ok(Self {
            n_version,
            llmq_type,
            quorum_hash,
            signers,
            valid_members,
            votes,
            quorum_public_key,
            quorum_vvec_hash,
            quorum_sig,
            members_sig,
        })
    }
}

/// `getmnlistd` request (spec 08; Core `CGetSimplifiedMNListDiff`,
/// `raptoreum-src/src/evo/simplifiedmns.h:83`): `baseBlockHash 32 | blockHash
/// 32`. Note Core's 12-char command spelling is `getmnlistd` (not
/// `getmnlistdiff` — see docs/spec/ERRATA.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GetMnListD {
    /// Base block the client already has (all-zero requests the full list).
    pub base_block_hash: Hash256,
    /// Block the client wants the diff applied to.
    pub block_hash: Hash256,
}

impl Encodable for GetMnListD {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        for &b in self.base_block_hash.as_bytes() {
            e.u8(b);
        }
        for &b in self.block_hash.as_bytes() {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for GetMnListD {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            base_block_hash: Hash256::from_stored(d.fixed::<32>()?),
            block_hash: Hash256::from_stored(d.fixed::<32>()?),
        })
    }
}

/// `mnlistdiff` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MnListDiff {
    pub base_block_hash: Hash256,
    pub block_hash: Hash256,
    /// Partial merkle tree between `blockHash` and `cbTx`
    /// (crate-local bytes-only codec, see [`crate::pmt`]).
    pub mtree: PartialMerkleTree,
    /// The block's coinbase transaction.
    pub cb_tx: CbTx,
    pub deleted_mns: Vec<Hash256>,
    pub mn_list: Vec<SmlEntry>,
    pub deleted_quorums: Vec<QuorumRef>,
    pub new_quorums: Vec<FinalCommitment>,
}

impl Encodable for MnListDiff {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        for &b in self.base_block_hash.as_bytes() {
            e.u8(b);
        }
        for &b in self.block_hash.as_bytes() {
            e.u8(b);
        }
        self.mtree.encode(e)?;
        self.cb_tx.encode(e)?;
        write_compact_size(e, self.deleted_mns.len() as u64)?;
        for h in &self.deleted_mns {
            for &b in h.as_bytes() {
                e.u8(b);
            }
        }
        write_compact_size(e, self.mn_list.len() as u64)?;
        for entry in &self.mn_list {
            entry.encode(e)?;
        }
        write_compact_size(e, self.deleted_quorums.len() as u64)?;
        for q in &self.deleted_quorums {
            q.encode(e)?;
        }
        write_compact_size(e, self.new_quorums.len() as u64)?;
        for q in &self.new_quorums {
            q.encode(e)?;
        }
        Ok(())
    }
}

impl Decodable for MnListDiff {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let base_block_hash = Hash256::from_stored(d.fixed::<32>()?);
        let block_hash = Hash256::from_stored(d.fixed::<32>()?);
        let mtree = PartialMerkleTree::decode(d)?;
        let cb_tx = CbTx::decode(d)?;
        let n_del = read_compact_size(d)?;
        if n_del > MAX_LIST_COUNT {
            return Err(DecodeError::Invalid(format!(
                "deletedMNs count {n_del} exceeds bound"
            )));
        }
        // F21: bound by the frame (32-byte hashes).
        let mut deleted_mns =
            Vec::with_capacity(bounded_capacity(n_del, d.remaining(), MIN_HASH_BYTES));
        for _ in 0..n_del {
            deleted_mns.push(Hash256::from_stored(d.fixed::<32>()?));
        }
        let n_mns = read_compact_size(d)?;
        if n_mns > MAX_LIST_COUNT {
            return Err(DecodeError::Invalid(format!(
                "mnList count {n_mns} exceeds bound"
            )));
        }
        // F21: bound by the frame.
        let mut mn_list =
            Vec::with_capacity(bounded_capacity(n_mns, d.remaining(), MIN_SML_ENTRY_BYTES));
        for _ in 0..n_mns {
            mn_list.push(SmlEntry::decode(d)?);
        }
        let n_delq = read_compact_size(d)?;
        if n_delq > MAX_LIST_COUNT {
            return Err(DecodeError::Invalid(format!(
                "deletedQuorums count {n_delq} exceeds bound"
            )));
        }
        // F21: bound by the frame.
        let mut deleted_quorums = Vec::with_capacity(bounded_capacity(
            n_delq,
            d.remaining(),
            MIN_QUORUM_REF_BYTES,
        ));
        for _ in 0..n_delq {
            deleted_quorums.push(QuorumRef::decode(d)?);
        }
        let n_newq = read_compact_size(d)?;
        if n_newq > MAX_LIST_COUNT {
            return Err(DecodeError::Invalid(format!(
                "newQuorums count {n_newq} exceeds bound"
            )));
        }
        // F21: bound by the frame.
        let mut new_quorums = Vec::with_capacity(bounded_capacity(
            n_newq,
            d.remaining(),
            MIN_FINAL_COMMITMENT_BYTES,
        ));
        for _ in 0..n_newq {
            new_quorums.push(FinalCommitment::decode(d)?);
        }
        Ok(Self {
            base_block_hash,
            block_hash,
            mtree,
            cb_tx,
            deleted_mns,
            mn_list,
            deleted_quorums,
            new_quorums,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F21: the frame, not the announced count, caps the reservation.
    #[test]
    fn bounded_capacity_frame_caps_the_reserve() {
        // The F21 headline: n_newq = 1,000,000 in a 4 MiB frame. Unbounded
        // this reserves ~309 MiB; capped it is remaining / 312 elements.
        assert_eq!(
            bounded_capacity(1_000_000, 4 * 1024 * 1024, MIN_FINAL_COMMITMENT_BYTES),
            4 * 1024 * 1024 / MIN_FINAL_COMMITMENT_BYTES
        );
        assert_eq!(
            bounded_capacity(1_000_000, 4 * 1024 * 1024, MIN_QUORUM_REF_BYTES),
            4 * 1024 * 1024 / MIN_QUORUM_REF_BYTES
        );
    }

    #[test]
    fn bounded_capacity_small_count_wins() {
        assert_eq!(bounded_capacity(5, 1_000_000, 100), 5);
        assert_eq!(bounded_capacity(10, 1_000_000, 100), 10); // exact fit
    }

    #[test]
    fn bounded_capacity_zero_count_or_remaining() {
        assert_eq!(bounded_capacity(0, 1_000, 1), 0);
        assert_eq!(bounded_capacity(1_000_000, 0, 1), 0);
    }

    #[test]
    fn bounded_capacity_one_byte_elements() {
        assert_eq!(bounded_capacity(1_000_000, 4_096, 1), 4_096);
    }

    #[test]
    fn bounded_capacity_element_larger_than_remaining() {
        assert_eq!(bounded_capacity(1_000_000, 100, MIN_SML_ENTRY_BYTES), 0);
    }

    #[test]
    fn bounded_capacity_huge_count_does_not_overflow() {
        assert_eq!(bounded_capacity(u64::MAX, 1_000, 8), 1_000 / 8);
        assert_eq!(bounded_capacity(u64::MAX, 0, 1), 0);
    }

    /// P6-A1a-F1: isValid 0 and 1 decode and re-encode byte-exactly.
    #[test]
    fn sml_entry_is_valid_zero_and_one_roundtrip() {
        for is_valid in [false, true] {
            let entry = SmlEntry {
                pro_reg_tx_hash: Hash256::ZERO,
                confirmed_hash: Hash256::ZERO,
                service: [0u8; 16],
                port: 0x1234,
                pub_key_operator: [7u8; 48],
                key_id_voting: [9u8; 20],
                is_valid,
            };
            let mut e = Encoder::new();
            entry.encode(&mut e).unwrap();
            let bytes = e.finish();
            assert_eq!(bytes.len(), 151);
            assert_eq!(bytes[150], is_valid as u8);
            let decoded = SmlEntry::decode(&mut Decoder::new(&bytes)).unwrap();
            assert_eq!(decoded, entry);
            // Re-encode must be byte-identical (the fuzz target's
            // invariant).
            let mut e2 = Encoder::new();
            decoded.encode(&mut e2).unwrap();
            assert_eq!(e2.finish(), bytes);
        }
    }

    /// P6-A1a-F1: a non-canonical isValid byte (Core reads any nonzero
    /// byte as true) is rejected, not mapped to false.
    #[test]
    fn sml_entry_is_valid_rejects_non_canonical_bytes() {
        for b in [2u8, 0x26, 0xff] {
            let mut bytes = vec![0u8; 151];
            bytes[150] = b; // isValid is the last byte
            let err = SmlEntry::decode(&mut Decoder::new(&bytes)).unwrap_err();
            assert!(
                matches!(err, DecodeError::Invalid(_)),
                "isValid={b}: got {err:?}"
            );
        }
    }
}
