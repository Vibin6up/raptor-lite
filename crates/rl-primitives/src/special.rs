//! Special transaction payloads (decode-only family) per spec 04 types 1–6.
//!
//! ProTx types 1–4 (ProReg/ProUpServ/ProUpReg/ProUpRev) and the quorum
//! commitment (type 6) are *decode-only* for the wallet: display, match by
//! bloom against fields, never constructed. This module freezes the
//! envelope shape; P1-A2 implements the field-level decode (CbTx v2 and
//! commitment also live here spiritually — the coinbase payload struct
//! itself is [`crate::tx::CoinbaseV2`]).
//!
//! Wire layouts mirror Raptoreum Core `develop@458a0693` (`src/evo/
//! providertx.h`, `src/llmq/quorums_commitment.h`, `src/evo/simplifiedmns.h`).

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder, read_varint};
use crate::hash::{Hash256, sha256d};

/// LLMQ type `LLMQ_100_60` (Raptoreum quorums_parameters.h).
pub const LLMQ_100_60: u8 = 100;
/// LLMQ type `LLMQ_50_60`.
pub const LLMQ_50_60: u8 = 101;

/// Decode-only envelope for ProTx payload bytes. The wallet never builds
/// these; it parses them for display and for matching its own entries
/// against the smartnode list (spec 08 §3.8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProTxPayload {
    /// 1 = ProReg, 2 = ProUpServ, 3 = ProUpReg, 4 = ProUpRev, 6 = quorum
    /// commitment (the tx-level `nType`).
    pub tx_type: u8,
    /// The raw payload bytes as serialized in the transaction.
    pub payload: Vec<u8>,
}

impl ProTxPayload {
    /// Parse a v3 extra payload for a known `nType` (spec 04), validating
    /// the per-type field layout against Core `providertx.h` /
    /// `quorums_commitment.h`:
    ///
    /// * type 1 `CProRegTx`: u16 version (=1), u16 nType (=0), u16 nMode
    ///   (=0), `collateralOutpoint` (32-byte hash + u32 index), `CService`
    ///   (16-byte address + big-endian port), 20-byte owner key, 48-byte
    ///   operator BLS key, 20-byte voting key, u16 operator reward,
    ///   var-bytes `scriptPayout`, 32-byte inputs hash, var-bytes signature.
    /// * type 2 `CProUpServTx`: u16 version (=1), 32-byte proTx hash,
    ///   `CService`, var-bytes operator payout script, 32-byte inputs
    ///   hash, 96-byte BLS signature.
    /// * type 3 `CProUpRegTx`: u16 version (=1), 32-byte proTx hash, u16
    ///   nMode (=0), 48-byte operator BLS key, 20-byte voting key,
    ///   var-bytes payout script, 32-byte inputs hash, var-bytes signature.
    /// * type 4 `CProUpRevTx`: u16 version (=1), 32-byte proTx hash, u16
    ///   reason (0–3), 32-byte inputs hash, 96-byte BLS signature.
    /// * type 6 `CFinalCommitmentTxPayload`: u16 version (=1), u32 height,
    ///   then a [`QuorumCommitment`] (validated via its `Decodable` impl).
    ///
    /// Trailing bytes or a non-conforming field make this fail with a
    /// typed error (AGENTS.md rule 5) — never panic.
    pub fn parse(tx_type: u8, payload: &[u8]) -> Result<Self, DecodeError> {
        match tx_type {
            1 => Self::validate_proreg(payload)?,
            2 => Self::validate_propupserv(payload)?,
            3 => Self::validate_propupreg(payload)?,
            4 => Self::validate_propuprev(payload)?,
            6 => Self::validate_quorum_commitment_tx(payload)?,
            t => {
                return Err(DecodeError::Invalid(format!(
                    "ProTx type {t} is not a ProTx-family type (expected 1–4 or 6)"
                )));
            }
        }
        Ok(Self {
            tx_type,
            payload: payload.to_vec(),
        })
    }

    /// Read the 18-byte `CService` used throughout the ProTx family: a
    /// 16-byte network address (10 zero bytes + `0xffff` + IPv4 for IPv4
    /// services, or raw IPv6) followed by the port big-endian.
    fn c_service(d: &mut Decoder) -> Result<(), DecodeError> {
        d.fixed::<16>()?; // address
        d.u8()?;
        d.u8()?; // port (big-endian)
        Ok(())
    }

    fn validate_proreg(b: &[u8]) -> Result<(), DecodeError> {
        let mut d = Decoder::new(b);
        if d.u16()? != 1 {
            return Err(DecodeError::Invalid("CProRegTx version must be 1".into()));
        }
        if d.u16()? != 0 || d.u16()? != 0 {
            return Err(DecodeError::Invalid(
                "CProRegTx nType/nMode must be 0 (only value supported)".into(),
            ));
        }
        d.fixed::<32>()?; // collateralOutpoint.hash
        d.u32()?; // collateralOutpoint.n
        Self::c_service(&mut d)?;
        d.fixed::<20>()?; // keyIDOwner
        d.fixed::<48>()?; // pubKeyOperator
        d.fixed::<20>()?; // keyIDVoting
        d.u16()?; // nOperatorReward
        d.var_bytes()?; // scriptPayout
        d.fixed::<32>()?; // inputsHash
        d.var_bytes()?; // vchSig
        Self::finished(&d, "CProRegTx")
    }

    fn validate_propupserv(b: &[u8]) -> Result<(), DecodeError> {
        let mut d = Decoder::new(b);
        if d.u16()? != 1 {
            return Err(DecodeError::Invalid(
                "CProUpServTx version must be 1".into(),
            ));
        }
        d.fixed::<32>()?; // proTxHash
        Self::c_service(&mut d)?;
        d.var_bytes()?; // scriptOperatorPayout
        d.fixed::<32>()?; // inputsHash
        d.fixed::<96>()?; // sig
        Self::finished(&d, "CProUpServTx")
    }

    fn validate_propupreg(b: &[u8]) -> Result<(), DecodeError> {
        let mut d = Decoder::new(b);
        if d.u16()? != 1 {
            return Err(DecodeError::Invalid("CProUpRegTx version must be 1".into()));
        }
        d.fixed::<32>()?; // proTxHash
        if d.u16()? != 0 {
            return Err(DecodeError::Invalid(
                "CProUpRegTx nMode must be 0 (only value supported)".into(),
            ));
        }
        d.fixed::<48>()?; // pubKeyOperator
        d.fixed::<20>()?; // keyIDVoting
        d.var_bytes()?; // scriptPayout
        d.fixed::<32>()?; // inputsHash
        d.var_bytes()?; // vchSig
        Self::finished(&d, "CProUpRegTx")
    }

    fn validate_propuprev(b: &[u8]) -> Result<(), DecodeError> {
        let mut d = Decoder::new(b);
        if d.u16()? != 1 {
            return Err(DecodeError::Invalid("CProUpRevTx version must be 1".into()));
        }
        d.fixed::<32>()?; // proTxHash
        let reason = d.u16()?;
        if reason > 3 {
            return Err(DecodeError::Invalid(format!(
                "CProUpRevTx reason {reason} out of range 0–3"
            )));
        }
        d.fixed::<32>()?; // inputsHash
        d.fixed::<96>()?; // sig
        Self::finished(&d, "CProUpRevTx")
    }

    fn validate_quorum_commitment_tx(b: &[u8]) -> Result<(), DecodeError> {
        let mut d = Decoder::new(b);
        if d.u16()? != 1 {
            return Err(DecodeError::Invalid(
                "CFinalCommitmentTxPayload version must be 1".into(),
            ));
        }
        d.u32()?; // nHeight
        QuorumCommitment::decode(&mut d)?;
        Self::finished(&d, "CFinalCommitmentTxPayload")
    }

    fn finished(d: &Decoder, what: &str) -> Result<(), DecodeError> {
        if d.is_finished() {
            Ok(())
        } else {
            Err(DecodeError::Invalid(format!(
                "{what}: {len} trailing byte(s) after payload end",
                len = d.remaining()
            )))
        }
    }
}

impl Encodable for ProTxPayload {
    /// Wire layout: the type's payload as-is (framing belongs to `RawTx`).
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.raw(&self.payload);
        Ok(())
    }
}

impl Decodable for ProTxPayload {
    /// Reads the payload as a var-bytes blob, the way `RawTx` frames
    /// `vExtraPayload`. The stream carries no type of its own, so the
    /// result has `tx_type == 0`; use [`ProTxPayload::parse`] with the
    /// enclosing transaction's `nType` instead.
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let payload = d.var_bytes()?;
        Ok(Self {
            tx_type: 0,
            payload,
        })
    }
}

/// The quorum commitment body (`CFinalCommitment`, spec 09). Decoded and
/// validated from wire bytes; the wallet displays it and hashes it but
/// never constructs one (P1-A2 decodes the fields: quorum height, members,
/// public keys, ChainLock signature).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumCommitment {
    /// Raw `CFinalCommitment` serialization (validated by `decode`).
    pub raw: Vec<u8>,
}

impl QuorumCommitment {
    /// `CFinalCommitment` digest — `SHA256d` over the raw stored bytes
    /// (Core `uint256::SerializeHash`). Feeds the `CbTx` quorum merkle
    /// root (spec 09) and chainlock verification.
    pub fn hash(&self) -> Hash256 {
        Hash256::of(&self.raw)
    }
}

impl Encodable for QuorumCommitment {
    /// Raw `CFinalCommitment` bytes, as-is.
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.raw(&self.raw);
        Ok(())
    }
}

impl Decodable for QuorumCommitment {
    /// Validate the `CFinalCommitment` layout (Core `quorums_commitment.h`):
    /// u16 version (1 or 2), u8 llmqType (100/101), 32-byte quorum hash,
    /// two `DYNBITSET`s (varint bit count + `ceil(n/8)` bytes, LSB-first)
    /// for signers and valid members, then — only when version > 1 —
    /// `(u8 bit, u16 votes)` records up to and including the `{0, 0}`
    /// sentinel, then 48-byte quorum public key, 32-byte vvec hash, 96-byte
    /// quorum signature and 96-byte members signature. Exact consumption
    /// is required.
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n = d.remaining();
        let raw = d.bytes(n)?.to_vec();
        validate_commitment(&raw)?;
        Ok(Self { raw })
    }
}

/// Field-level validation for [`QuorumCommitment::decode`] (see its docs
/// for the layout).
fn validate_commitment(raw: &[u8]) -> Result<(), DecodeError> {
    let mut d = Decoder::new(raw);
    let version = d.u16()?;
    match version {
        1 | 2 => {}
        v => {
            return Err(DecodeError::Invalid(format!(
                "CFinalCommitment version {v} (expected 1 or 2)"
            )));
        }
    }
    let llmq = d.u8()?;
    if llmq != LLMQ_100_60 && llmq != LLMQ_50_60 {
        return Err(DecodeError::Invalid(format!(
            "CFinalCommitment llmqType {llmq} (expected 100 or 101)"
        )));
    }
    d.fixed::<32>()?; // quorumHash
    dyn_bitset(&mut d)?; // signers
    dyn_bitset(&mut d)?; // valid_members
    if version > 1 {
        loop {
            let _bit = d.u8()?;
            let votes = d.u16()?;
            if votes == 0 {
                break; // `{0, 0}` sentinel is consumed
            }
        }
    }
    d.fixed::<48>()?; // quorumPublicKey
    d.fixed::<32>()?; // quorumVVecHash
    d.fixed::<96>()?; // quorumSig
    d.fixed::<96>()?; // membersSig
    if d.is_finished() {
        Ok(())
    } else {
        Err(DecodeError::Invalid(format!(
            "CFinalCommitment: {} trailing byte(s)",
            d.remaining()
        )))
    }
}

/// Read one Core `DYNBITSET` (varint bit count + `ceil(n/8)` bytes) and
/// discard it — used by [`QuorumCommitment::decode`].
fn dyn_bitset(d: &mut Decoder) -> Result<(), DecodeError> {
    let n_bits = read_varint(d)?;
    let available = d.remaining();
    let n_bytes = n_bits.saturating_add(7) / 8;
    if n_bytes > available as u64 {
        return Err(DecodeError::Truncated {
            needed: n_bytes as usize,
            available,
        });
    }
    d.bytes(n_bytes as usize)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Smartnode list (spec 08 §3.8)
// ---------------------------------------------------------------------------

/// One element of the smartnode list (`CSimplifiedMnList::entryHash` input;
/// 151 bytes on the wire).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmlEntry {
    /// The `proRegTxHash` that identifies this node (stored byte order).
    pub pro_reg_tx_hash: Hash256,
    /// Confirmed hash of the ProRegTx.
    pub confirmed_hash: Hash256,
    /// 16-byte network address (10 zero bytes + `0xffff` + IPv4 for IPv4
    /// services, or raw IPv6).
    pub net_addr: [u8; 16],
    /// Service port (big-endian on the wire after `net_addr`).
    pub port: u16,
    /// 48-byte BLS operator public key.
    pub operator_pub_key: [u8; 48],
    /// 20-byte voting key ID (stored byte order).
    pub key_id_voting: [u8; 20],
    /// Validity flag (last wire byte).
    pub is_valid: bool,
}

impl SmlEntry {
    /// The 151-byte wire serialization of this entry.
    pub fn serialize(&self) -> [u8; 151] {
        let mut out = [0u8; 151];
        let mut o = 0usize;
        out[o..o + 32].copy_from_slice(self.pro_reg_tx_hash.as_bytes());
        o += 32;
        out[o..o + 32].copy_from_slice(self.confirmed_hash.as_bytes());
        o += 32;
        out[o..o + 16].copy_from_slice(&self.net_addr);
        o += 16;
        out[o..o + 2].copy_from_slice(&self.port.to_be_bytes());
        o += 2;
        out[o..o + 48].copy_from_slice(&self.operator_pub_key);
        o += 48;
        out[o..o + 20].copy_from_slice(&self.key_id_voting);
        o += 20;
        out[o] = self.is_valid as u8;
        out
    }

    /// Entry hash = `SHA256d` of the 151-byte wire serialization
    /// (Core `CSimplifiedMnList::CalcHash`).
    pub fn hash(&self) -> Hash256 {
        Hash256::of(&self.serialize())
    }
}

impl Encodable for SmlEntry {
    /// Wire layout: 32-byte proRegTxHash, 32-byte confirmedHash, 16-byte
    /// network address, u16 big-endian port, 48-byte operator key, 20-byte
    /// voting key ID, 1-byte validity flag (151 bytes total).
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.raw(&self.serialize());
        Ok(())
    }
}

impl Decodable for SmlEntry {
    /// Reads the fixed 151-byte layout; the port is big-endian while
    /// everything else is raw bytes (hashes keep their stored order).
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let pro_reg_tx_hash = Hash256::decode(d)?;
        let confirmed_hash = Hash256::decode(d)?;
        let net_addr = d.fixed()?;
        let port = u16::from_be_bytes([d.u8()?, d.u8()?]);
        let operator_pub_key = d.fixed::<48>()?;
        let key_id_voting = d.fixed::<20>()?;
        let is_valid = d.u8()? != 0;
        Ok(Self {
            pro_reg_tx_hash,
            confirmed_hash,
            net_addr,
            port,
            operator_pub_key,
            key_id_voting,
            is_valid,
        })
    }
}

/// Merkle root of a (possibly merged) smartnode list — Core
/// `CSimplifiedMnList::CalcMerkleRoot`: entries sorted by `proRegTxHash`
/// with a plain signed byte comparison (little-endian memcmp, i.e. the
/// stored byte order — **not** the display-reversed hex order; see
/// `test-vectors/mnlistdiff/README.md`), then the standard Bitcoin-style
/// merkle over the entry hashes.
pub fn sml_merkle_root(entries: &[SmlEntry]) -> Hash256 {
    let mut leaves: Vec<[u8; 32]> = Vec::with_capacity(entries.len());
    let mut sorted = entries.iter().collect::<Vec<_>>();
    sorted.sort_by(|a, b| {
        a.pro_reg_tx_hash
            .as_bytes()
            .cmp(b.pro_reg_tx_hash.as_bytes())
    });
    for e in sorted {
        // natural-order digest bytes (Core uint256 internal representation)
        leaves.push(sha256d(&e.serialize()));
    }
    Hash256::from_stored(merkle_raw(&leaves))
}

/// Merkle root over quorum commitments — Core
/// `CalcCbTxMerkleRootQuorums`: one leaf per commitment, the leaf being
/// `SerializeHash` = `sha256d` of the raw commitment in stored byte order;
/// leaves are sorted **ascending by leaf digest** (memcmp — Core's
/// `std::sort` over `vector<uint256>`), then the standard double-SHA256
/// merkle. Returns the display-order root.
pub fn quorum_merkle_root(commitments: &[QuorumCommitment]) -> Hash256 {
    let mut leaves: Vec<[u8; 32]> = commitments.iter().map(|c| sha256d(&c.raw)).collect();
    leaves.sort();
    Hash256::from_stored(merkle_raw(&leaves))
}

/// Bitcoin-style merkle over raw 32-byte digests (Core `ComputeMerkleRoot`):
/// an odd trailing node is duplicated; parents are `SHA256d(left || right)`.
///
/// Core operates on `uint256` internal (little-endian) bytes, i.e. the
/// *natural* double-SHA256 digest output as produced, at every level —
/// reversal happens only in `GetHex` at the very end. Inputs here must
/// therefore be natural-order digests; the returned value is the root in
/// the same natural order, ready for `Hash256::from_stored` (whose
/// `Display` then applies the final reversal). Empty input → zero hash.
fn merkle_raw(leaves: &[[u8; 32]]) -> [u8; 32] {
    let mut level: Vec<[u8; 32]> = leaves.to_vec();
    if level.is_empty() {
        return [0u8; 32];
    }
    while level.len() > 1 {
        if level.len() % 2 == 1 {
            // len > 1 and odd ⇒ len ≥ 3, so this index is always valid.
            level.push(level[level.len() - 1]);
        }
        let mut next = Vec::with_capacity(level.len() / 2);
        let mut i = 0;
        while i < level.len() {
            let mut buf = [0u8; 64];
            buf[..32].copy_from_slice(&level[i]);
            buf[32..].copy_from_slice(&level[i + 1]);
            next.push(sha256d(&buf));
            i += 2;
        }
        level = next;
    }
    level[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAINNET_SML_ROOT: &str =
        "e6452a9d1c5faf59cc08484cae176ff78db6458ac28e1803d4b3cc525a85c7fa";
    const REGTEST_FULL_ROOT: &str =
        "558272bdbf07c29164308d609cbac03c5adbb3a9bf854b2c0e9fec97e18f3013";
    const REGTEST_MERGED_ROOT: &str =
        "4d8784ac83632d1d99dfd224776872912bd32a287b0bc1c9aea3956c33e71466";
    const REGTEST_QUORUM_ROOT: &str =
        "a53018c7424a3b539c933b823f4629ef031ea6afbd5cacd8ce70d52b55bc7976";

    // Captured vectors (test-vectors/tx/ + test-vectors/mnlistdiff/, LOCK-pinned).
    const TYPE1: &str = "01000000000000000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000ffff7f000001644f759be7a37fac1070c7e1368db5521f383c2e42ea150c48654dd0260d46a97a5daad39a739aedbc35bd54359f972ed11986649fbd95e4a85d19b2795591f6af9815920344648b9b0e687831e942e096370124ba89d20484d900001976a9146e800dbf943053c1e9519ebbb1082ee31e0f26f588ac2c0a540f7f77a86c2425f75c4d72151b513b58f2dcdc8a2e44f28bdf32bb85af00";
    const TYPE2: &str = "01008e2d52f87c529f49d409d3dc73c508686bb9f73ed849a8c61b8b841f7423b3dd00000000000000000000ffff7f000001634f00c5378a2189e041e27142e1311398b7ad2031982f4965f15c63443c61735f71e80b49d164548ffd223a263ca730b3d7b2236375c824407aea352b087a899c05d17acc85fc89f0293d9273e7c9af5632f418ccf3ac64df9ec0ec3ae5701df6d8fa08824275a4a75a1595744ad607553fea8fc28b2e828983f81fdf556e0db6adb9";
    const TYPE3: &str = "01008e2d52f87c529f49d409d3dc73c508686bb9f73ed849a8c61b8b841f7423b3dd0000009f7544e95d833810fb3645e074681e0889f574e1ae40b5b69df0fb83fe0a778147867cbc78635d99ce2ac31ef218a3648b9b0e687831e942e096370124ba89d20484d91976a9146e800dbf943053c1e9519ebbb1082ee31e0f26f588ac13d1252563804410e91e3bb19e65ab09d9c2042f8e7db7de0fcd8915f7e0b2784120d38903ed50a6fc4a0f41427673c33be66e733f007dd32fb5b472ebabd658a7b3382f5315595c365e5e20d3cc088e229b62284edc98b04c15982e667969ee66e3";
    const TYPE4: &str = "01008e2d52f87c529f49d409d3dc73c508686bb9f73ed849a8c61b8b841f7423b3dd000013686205f196d160c08373dd27bacd3407ba5bbb8cccc33e7073dc25f75b158b8ac750f623cb4164798eeafde98650b08ece00ef9f9f452eed3d0d1524bcd2274f6d8541c52847997bbb570845478dff03cb0e6aa8008d03eb1b2b6c26141e3f03fb0dc0831c40c8b85be6f20ac055ab299c75c9c790a7e572e908f0eb6d7946";
    const TYPE6: &str = "010053030000020064946585a30520d40770d8d76f151e1b8e8935608be1f612cf35741000f3dced0a030703070000008aabe359f4073d17cb349547dbcb32728abd64ae3747757e643b18cfa1a86aa1331a0ce85c4a05764dcb98e0911c0a886a9c78ca28072c6e6ea894c5ae31fc6b2f99480b21486f9b97814dbfd5ab13fe145cfaacbf0ff7842c74da620b7bdbc93c90179ab7b90e043175255abd912a33484d49a1d73eb503bddb1c5d5b7f6ec20bc2f4ec68fc12b8a0cffc64c9c2bfa67e5104c87785ae9128c03a501ff51498630f9c5753a1c52c9c50fb5fd7e8e38b1072ef8dffeb7d801103dcf9c23b2ccc802df1e687e2855d614fe652ce3fb42feb595f0cda429980a020a22b93e7faad11958df8eded494b34fb645da55aa5cd85ef62e18caeedec098c9e24738a3ecba7f86b45eb0158b97d0ac3314cf6a3c2";
    const QC0: &str = "020064946585a30520d40770d8d76f151e1b8e8935608be1f612cf35741000f3dced0a030703070000008aabe359f4073d17cb349547dbcb32728abd64ae3747757e643b18cfa1a86aa1331a0ce85c4a05764dcb98e0911c0a886a9c78ca28072c6e6ea894c5ae31fc6b2f99480b21486f9b97814dbfd5ab13fe145cfaacbf0ff7842c74da620b7bdbc93c90179ab7b90e043175255abd912a33484d49a1d73eb503bddb1c5d5b7f6ec20bc2f4ec68fc12b8a0cffc64c9c2bfa67e5104c87785ae9128c03a501ff51498630f9c5753a1c52c9c50fb5fd7e8e38b1072ef8dffeb7d801103dcf9c23b2ccc802df1e687e2855d614fe652ce3fb42feb595f0cda429980a020a22b93e7faad11958df8eded494b34fb645da55aa5cd85ef62e18caeedec098c9e24738a3ecba7f86b45eb0158b97d0ac3314cf6a3c2";
    const QC1: &str = "010064e709fc2195c7b4078de387145edb8fb5f81a46d2e5ceb63c6dc78c59fde0032b030703070aa51bb391d388d3c7f4378081c91f5ecd9a5fd391ebcd52cdfce70e6e154e1e80275487a6c09263706959f51d406f434b505aa49d1132899fae36d8b451f689b421a3b59933033ca1ce2e52b645a74c80da8a2398f10f53fa95e25b82d3153f606c12878314f1a88cb8fdd3496e973a4fa5b87c01d9335471810052a3ce9f0d0f9b91b3158af7e8d9f3f9230103e193cece153fd7c53c1ffdd50612ea9299f1de2343307c43a5f30bc9e5847a451ebc837fdf0f63aaabf3904f96b4348a6d52990cfb2331e5eee09c5a38b0081fa54584a527bebc68b02f722c7fa73e32a50b00db871e59331c51b874e742ee7f6daf5f3b7bbde63ff0d95af631d1be100f294db80c30816bff7e33318c1e6d98c1f2";
    const QC2: &str = "020065946585a30520d40770d8d76f151e1b8e8935608be1f612cf35741000f3dced0a030703070000000ccf05f16b4674dead56770b2dc015bbc1fbaabfecc187c4d459110d3e22be15e9a521704c299bbe8373305d0399a80242e4ac415cc94ea12e12bfab96a09d3a959805073624b578af4bb82023c8c72b0ad439102f309f4e77182ec23ce18ae013b2874a30cf6657ce7a4d571bc2fb38337615412bf0c55d261fe0a9a24fdf3d1436cbb68d12f0531a95d4df3be5323063f9f9e033e60dbe5c68084f7c4b7d2bee4f74b9d8e9507e2befdc9494f1245687dc11e57f7d9a89639205e9dc4aadc141881f0460d99925b5fc4374f8b1e8efab3cb18e80f61984c799fcaab5c07458113a34e5e19ad8f0599732bd8e5cfc6214d331a8bfdde67e1fd72b438233cc2317b91ff5cbaa86a4b5c610d9819b2992";
    const SML0: &str = "206b44dbde90c02d6fa3115cb28d50934460053c102708697b118c5678ad0464724b8d783123ea636965a813bb7e31c193999907b640b5dff2df5069496fabb900000000000000000000ffff7f000001338282fd8e79dcb93f091d86b424a929038e8a7fc071144daf1095a35868f57780faedd576c5bacae485672c5b707a04a5194213ea9864004983ee6edf7a28bc8f690f12543701";
    const SML1: &str = "e3f818f00e5a7c6d74b74b65e4a8db3932f26ce8670b095cac7c07c231bfb641d6449e9dbf3f3a9b1d9802fb72f2ce0a78722f2dadbf9d23d56df87cd44fcd810000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000004f18b719e805021198e913c3b4e02c022b015b5100";
    const SML2: &str = "8ab84945dcdeea214c5dec3b6f3ab8c2c4d0d696c4c1e77a1eb472d6861d024b73f325bbb5ce946e5013e603fa8cb1843498734518a8ada407d524cac2aabe4b0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000007cda325a1375d2b0e5ee72c091b58a60d920da9200";
    const SML3: &str = "6cd06097ca1960104650407ba74d56b53c7840070822e328952caccdfc17838a6bfa3c930c6163d6c67c10a913f62ac4807baa8f2d45987acc004dc718e4850900000000000000000000ffff7f000001338409c344901c8445ddf9aae8d344b2e45659032868464b19984a727852d2fc82c338d6dd77fa842316c20d192a213126ae7237683ccb01dd61e3a75f87d8eeb7a0cb2ef82e01";
    const SML4: &str = "6d4ced715cd1475ed0f1cf1bd501218f721706b058e2e14a83ee9b6549c45807f67ca5c1a4c7fe697748c4001448bb126068997b80ae4009bbc80e0025bd412a00000000000000000000ffff7f000001338389500baff254920a431c561465246325505a96250c7fbc1a247dd0b7281c0844fb423d9a9b5ff1b6d5eafff9e55d5ef4b4850bd77c215166c97dc78b0c64ce25db42ef3301";
    const SML5: &str = "8e2d52f87c529f49d409d3dc73c508686bb9f73ed849a8c61b8b841f7423b3dd4bb955bfd37312597f1789bdda8f391676b2a32e2d4c0884c2d477ad4691f745000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000648b9b0e687831e942e096370124ba89d20484d900";
    const SML6: &str = "f28fa771d426f6913432b688b064cbd8cdf0da8b902811ca307b281778d705c8a2dd6848a86b2248118fb07c9e19c01c96096900d4a6b1e1a9e9d4e0d811fc4d00000000000000000000ffff7f0000013381843612b8e85e3e69cff86255ab781233a00701f994ef3a7d62df2865deb9729ef0d0b4f34df394f128241db8eb51e290e8c9798fb0164b99efabbf6f4b88376f388d2d6501";
    const SML_INC: &str = "e4ba9e46229ba30aba9cefdd10206d6caae1829b36b7f2a7407cac3d642a3e1a000000000000000000000000000000000000000000000000000000000000000000000000000000000000ffff7f0000016e3a0016d49a6ba8df8b58fcc6e0d61672dbe8de0d9b55d31da623dc814eed592493ac33b7885eba8ddffe4a116fc78586978cc67130c09d72eb238b335ef538ca5c60122bf701";

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn protx_family_parse_roundtrips() {
        // decode → re-encode byte-identical (card oracle), for types 1–4.
        for (ty, payload) in [(1u8, TYPE1), (2, TYPE2), (3, TYPE3), (4, TYPE4)] {
            let raw = hex(payload);
            let p = ProTxPayload::parse(ty, &raw).unwrap();
            assert_eq!(p.tx_type, ty);
            let mut e = Encoder::new();
            p.encode(&mut e).unwrap();
            assert_eq!(e.finish(), raw, "type {ty} round-trip");
        }
    }

    #[test]
    fn protx_type6_commitment_tx_roundtrips() {
        let raw = hex(TYPE6);
        let p = ProTxPayload::parse(6, &raw).unwrap();
        let mut e = Encoder::new();
        p.encode(&mut e).unwrap();
        assert_eq!(e.finish(), raw);
        // inner commitment must be a valid standalone commitment
        let qc = QuorumCommitment::decode(&mut Decoder::new(&raw[6..])).unwrap();
        assert_eq!(qc.raw, raw[6..]);
    }

    #[test]
    fn protx_parse_rejects_garbage() {
        // unknown / out-of-family types
        let p = ProTxPayload::parse(0, &[1, 2, 3]);
        assert!(matches!(p, Err(DecodeError::Invalid(_))));
        assert!(matches!(
            ProTxPayload::parse(5, &[]),
            Err(DecodeError::Invalid(_))
        ));
        assert!(matches!(
            ProTxPayload::parse(7, &[]),
            Err(DecodeError::Invalid(_))
        ));
        // truncated payloads
        let t1 = hex(TYPE1);
        assert!(matches!(
            ProTxPayload::parse(1, &t1[..t1.len() - 1]),
            Err(DecodeError::Truncated { .. })
        ));
        // trailing bytes
        let mut padded = t1.clone();
        padded.push(0);
        assert!(matches!(
            ProTxPayload::parse(1, &padded),
            Err(DecodeError::Invalid(_))
        ));
        // wrong version
        let mut badver = hex(TYPE2);
        badver[0] = 2;
        assert!(matches!(
            ProTxPayload::parse(2, &badver),
            Err(DecodeError::Invalid(_))
        ));
        // type 4 reason out of range
        let mut badreason = hex(TYPE4);
        badreason[34] = 4;
        assert!(matches!(
            ProTxPayload::parse(4, &badreason),
            Err(DecodeError::Invalid(_))
        ));
        // commitment with impossible llmq type
        let mut badllmq = hex(QC0);
        badllmq[2] = 7;
        assert!(matches!(
            QuorumCommitment::decode(&mut Decoder::new(&badllmq)),
            Err(DecodeError::Invalid(_))
        ));
        // commitment missing the vote sentinel
        let qc = hex(QC0);
        let mut no_sentinel = qc.clone();
        no_sentinel.pop(); // chop the final 0x00 of membersSig tail? no — truncate mid-structure
        assert!(matches!(
            QuorumCommitment::decode(&mut Decoder::new(&no_sentinel)),
            Err(DecodeError::Truncated { .. })
        ));
    }

    #[test]
    fn commitment_decode_roundtrips_all_three() {
        for v in [QC0, QC1, QC2] {
            let raw = hex(v);
            let qc = QuorumCommitment::decode(&mut Decoder::new(&raw)).unwrap();
            assert_eq!(qc.raw, raw);
            let mut e = Encoder::new();
            qc.encode(&mut e).unwrap();
            assert_eq!(e.finish(), raw);
        }
    }

    #[test]
    fn commitment_hash_drives_quorum_root() {
        // quorum merkle root recorded in the regtest capture's CbTx
        let qs: Vec<QuorumCommitment> = [QC0, QC1, QC2]
            .iter()
            .map(|v| QuorumCommitment::decode(&mut Decoder::new(&hex(v))).unwrap())
            .collect();
        assert_eq!(quorum_merkle_root(&qs).to_string(), REGTEST_QUORUM_ROOT);
    }

    fn sml_entries() -> Vec<SmlEntry> {
        [SML0, SML1, SML2, SML3, SML4, SML5, SML6]
            .iter()
            .map(|v| SmlEntry::decode(&mut Decoder::new(&hex(v))).unwrap())
            .collect()
    }

    #[test]
    fn sml_entry_roundtrip_and_root_regtest_full() {
        let es = sml_entries();
        for e in &es {
            let mut enc = Encoder::new();
            e.encode(&mut enc).unwrap();
            assert_eq!(enc.finish(), e.serialize());
        }
        assert_eq!(sml_merkle_root(&es).to_string(), REGTEST_FULL_ROOT);
    }

    #[test]
    fn sml_root_merged_with_incremental() {
        let mut es = sml_entries();
        es.push(SmlEntry::decode(&mut Decoder::new(&hex(SML_INC))).unwrap());
        assert_eq!(sml_merkle_root(&es).to_string(), REGTEST_MERGED_ROOT);
    }

    #[test]
    fn sml_root_sorts_by_stored_bytes_not_display_order() {
        // entry0 (0x20…) < entry1 (0xe3…) in stored memcmp, but display
        // (reversed) hex has entry1 (0x41…) < entry0 (0x64…). Passing the
        // list in display order must NOT change the root.
        let es = sml_entries();
        let mut display_order = es.clone();
        display_order[0] = display_order[1].clone();
        display_order[1] = es[0].clone();
        assert_ne!(
            display_order[0].pro_reg_tx_hash.to_string(),
            display_order[1].pro_reg_tx_hash.to_string()
        );
        assert_eq!(
            sml_merkle_root(&display_order).to_string(),
            REGTEST_FULL_ROOT
        );
        // …and the naive display-order merkle is a different value:
        let leaves: Vec<[u8; 32]> = display_order
            .iter()
            .map(|e| sha256d(&e.serialize()))
            .collect();
        assert_ne!(
            Hash256::from_stored(merkle_raw(&leaves)).to_string(),
            REGTEST_FULL_ROOT
        );
    }

    #[test]
    fn sml_root_mainnet_full_vector() {
        // 1023-entry full capture (test-vectors LOCK-pinned): a line-based
        // extractor keeps the test dependency-free.
        let json: &str = include_str!("../../../test-vectors/mnlistdiff/full_base0_tip.json");
        let mut entries: Vec<SmlEntry> = Vec::new();
        let mut in_list = false;
        for line in json.lines() {
            let t = line.trim_start();
            if !in_list {
                if t == "\"mn_list\": [" {
                    in_list = true;
                }
                continue;
            }
            if t == "]," {
                in_list = false;
                continue;
            }
            if let Some(rest) = t.strip_prefix("\"raw_hex\": \"") {
                let h = match rest.strip_suffix('"') {
                    Some(h) => h,
                    None => panic!("vector format drift"),
                };
                let raw = hex(h);
                let entry = match SmlEntry::decode(&mut Decoder::new(&raw)) {
                    Ok(e) => e,
                    Err(err) => panic!("vector entry must decode: {err:?}"),
                };
                entries.push(entry);
            }
        }
        assert_eq!(entries.len(), 1023, "mainnet full vector size");
        assert_eq!(sml_merkle_root(&entries).to_string(), MAINNET_SML_ROOT);
    }
}
