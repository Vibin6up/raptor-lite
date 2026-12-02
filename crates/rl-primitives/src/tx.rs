//! Transactions per spec 04-transactions (frozen in P0-06, signatures only).
//!
//! Serialization contract (verbatim from spec 04): `int32 n32bitVersion =
//! nVersion | (nType << 16)`, then `vin`, `vout`, `nLockTime`, then **if
//! `nVersion == 3 && nType != 0`: `vExtraPayload` as var-bytes**. No SegWit.
//! `txid = SHA256d(serialization)`.
//!
//! All behaviour (serialization, parsing, txid, per-type payloads) is
//! `unimplemented!()` here and tracked in `docs/spec/P1-CHECKLIST.md`; P1-B1
//! (tx core) and P1-A2 (coinbase v2 / quorum commitment payloads) remove the
//! bodies. The type *shapes* below are frozen: adding a field or changing a
//! type is a contract change (PLAN §4.7).

use crate::encoding::{
    Decodable, DecodeError, Decoder, Encodable, Encoder, read_varint, write_csize,
};
use crate::hash::Hash256;

/// A transaction id (256-bit sha256d of the serialized transaction; stored in
/// Core's internal byte order, printed reversed — AGENTS.md rule 7, spec 04).
pub type Txid = Hash256;

/// Reference to a specific output of a previous transaction (spec 04).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OutPoint {
    /// The referenced transaction's txid (wire order inside).
    pub txid: Txid,
    /// Index of the referenced output within that transaction.
    pub vout: u32,
}

impl Encodable for OutPoint {
    /// Wire layout: 32-byte txid, 4-byte little-endian vout.
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.raw(self.txid.as_bytes());
        e.u32(self.vout);
        Ok(())
    }
}

impl Decodable for OutPoint {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let txid = Txid::from_stored(d.fixed::<32>()?);
        let vout = d.u32()?;
        Ok(OutPoint { txid, vout })
    }
}

/// An input consuming a previous output (spec 04).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxIn {
    /// The spent outpoint.
    pub prev_out: OutPoint,
    /// Signature script (raw script bytes; see [`crate::script::Script`]).
    pub script_sig: Vec<u8>,
    /// BIP-like sequence number (`0xFFFFFFFF` = final).
    pub sequence: u32,
}

impl Encodable for TxIn {
    /// Wire layout: outpoint, var-bytes scriptSig, 4-byte sequence.
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        self.prev_out.encode(e)?;
        write_csize(e, self.script_sig.len() as u64);
        e.raw(&self.script_sig);
        e.u32(self.sequence);
        Ok(())
    }
}

impl Decodable for TxIn {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let prev_out = OutPoint::decode(d)?;
        let n = read_varint(d)?;
        // Bounded by the remaining slice; no unchecked allocation.
        let script_sig = d.bytes(n as usize)?.to_vec();
        let sequence = d.u32()?;
        Ok(TxIn {
            prev_out,
            script_sig,
            sequence,
        })
    }
}

/// An output paying a value to a script (spec 04).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxOut {
    /// Amount in satoshi (asset transfer outputs carry 0 RTM, spec 06).
    pub value: u64,
    /// The `scriptPubKey` as raw script bytes.
    pub script: Vec<u8>,
}

impl Encodable for TxOut {
    /// Wire layout: 8-byte little-endian value, var-bytes scriptPubKey.
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.u64(self.value);
        write_csize(e, self.script.len() as u64);
        e.raw(&self.script);
        Ok(())
    }
}

impl Decodable for TxOut {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let value = d.u64()?;
        let n = read_varint(d)?;
        let script = d.bytes(n as usize)?.to_vec();
        Ok(TxOut { value, script })
    }
}

/// Transaction type — the upper byte of the serialized `nVersion` (spec 04).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TxType {
    /// Normal pay tx (0) — send/receive.
    Normal,
    /// ProReg (1) — decode only.
    ProReg,
    /// ProUpServ (2) — decode only.
    ProUpServ,
    /// ProUpReg (3) — decode only.
    ProUpReg,
    /// ProUpRev (4) — decode only.
    ProUpRev,
    /// Coinbase (`CbTx` v2, 5).
    Coinbase,
    /// Quorum commitment (6) — decode only.
    QuorumCommitment,
    /// Future (`CFutureTx`, 7) — build + receive + display.
    Future,
    /// NewAsset (8) — read metadata.
    NewAsset,
    /// UpdateAsset (9) — read metadata changes.
    UpdateAsset,
    /// MintAsset (10) — recognise.
    MintAsset,
}

impl TxType {
    /// Map a wire `nType` byte to the enum.
    pub fn from_u8(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(TxType::Normal),
            1 => Ok(TxType::ProReg),
            2 => Ok(TxType::ProUpServ),
            3 => Ok(TxType::ProUpReg),
            4 => Ok(TxType::ProUpRev),
            5 => Ok(TxType::Coinbase),
            6 => Ok(TxType::QuorumCommitment),
            7 => Ok(TxType::Future),
            8 => Ok(TxType::NewAsset),
            9 => Ok(TxType::UpdateAsset),
            10 => Ok(TxType::MintAsset),
            other => Err(DecodeError::Invalid(format!(
                "unknown transaction type {other} (expected 0..=10)"
            ))),
        }
    }

    /// The wire `nType` byte for this type.
    pub const fn to_u8(self) -> u8 {
        match self {
            TxType::Normal => 0,
            TxType::ProReg => 1,
            TxType::ProUpServ => 2,
            TxType::ProUpReg => 3,
            TxType::ProUpRev => 4,
            TxType::Coinbase => 5,
            TxType::QuorumCommitment => 6,
            TxType::Future => 7,
            TxType::NewAsset => 8,
            TxType::UpdateAsset => 9,
            TxType::MintAsset => 10,
        }
    }
}

/// A Raptoreum transaction (spec 04). No SegWit; the v3 extended payload is
/// carried in [`RawTx::extra_payload`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawTx {
    /// `nVersion` (low 16 bits of the serialized int32).
    pub version: u32,
    /// The transaction type (upper 16 bits of the serialized int32; Core
    /// `nType` is `uint16_t`). Real transactions use types 0–10, but the
    /// codec must round-trip any value losslessly.
    pub tx_type: u16,
    /// Inputs in order.
    pub inputs: Vec<TxIn>,
    /// Outputs in order.
    pub outputs: Vec<TxOut>,
    /// Lock time (seconds or block height, per the high bit).
    pub nlocktime: u32,
    /// `vExtraPayload` — present only when `version == 3 && tx_type != 0`
    /// (the per-type payload: future/asset/coinbase v2/…).
    pub extra_payload: Vec<u8>,
}

impl RawTx {
    /// The serialized `n32bitVersion` = `nVersion | (nType << 16)`.
    pub const fn n32bit_version(&self) -> u32 {
        (self.version & 0xFFFF) | ((self.tx_type as u32) << 16)
    }

    /// Whether Core excludes this transaction from **every** filtered block
    /// (`merkleblock`) — even when the peer's bloom filter matches it
    /// (P4-B1-F4; see `docs/spec/ERRATA.md`).
    ///
    /// Raptoreum Core 458a069 `src/merkleblock.cpp:37-49`: `CMerkleBlock` is
    /// built from a fixed `allowedTxTypes` set `{NORMAL, PROVIDER_REGISTER,
    /// PROVIDER_UPDATE_SERVICE, PROVIDER_UPDATE_REGISTRAR,
    /// PROVIDER_UPDATE_REVOKE, COINBASE}` (types 0–5) and marks a tx
    /// eligible only when `tx.nVersion != 3 || allowedTxTypes.count(nType)`.
    /// So a version-3 tx of type 6–10 (quorum commitment 6, future 7,
    /// assets 8–10 — unknown types included) is *silently dropped* from the
    /// partial tree on every peer, mainnet included; the mempool still
    /// relays it. An SPV wallet can only learn about such a tx from a full
    /// block (`rl_spv::sync::TcpSegmentFetcher::fetch_full_block`), never
    /// from a filtered one.
    #[must_use]
    pub const fn hidden_from_filtered_blocks(&self) -> bool {
        self.version == 3 && self.tx_type > 5
    }

    /// `SHA256d(serialization)` — the txid. Stored bytes are Core's internal
    /// (wire) digest; the display form is reversed (AGENTS.md rule 7).
    pub fn txid(&self) -> Txid {
        let mut e = Encoder::new();
        if self.encode(&mut e).is_err() {
            // Unreachable: `encode` only writes fixed-width fields and
            // bounded var-bytes, so it cannot fail for a constructed RawTx.
            return Txid::ZERO;
        }
        Hash256::of(&e.finish())
    }
}

/// Cap on inputs/outputs accepted by [`RawTx::decode`] — a hostile length
/// prefix must not size an allocation. The largest corpus vector has 26
/// inputs; a 4 MB block cannot carry more than ~100k minimal 36-byte inputs,
/// so this never fires on a valid transaction.
const MAX_IO_COUNT: u64 = 200_000;

impl Encodable for RawTx {
    /// Full spec 04 layout: n32bitVersion, vin, vout, nLockTime, vExtraPayload
    /// (only when `version == 3 && tx_type != 0`).
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.u32(self.n32bit_version());
        write_csize(e, self.inputs.len() as u64);
        for input in &self.inputs {
            input.encode(e)?;
        }
        write_csize(e, self.outputs.len() as u64);
        for output in &self.outputs {
            output.encode(e)?;
        }
        e.u32(self.nlocktime);
        if self.version == 3 && self.tx_type != 0 {
            write_csize(e, self.extra_payload.len() as u64);
            e.raw(&self.extra_payload);
        }
        Ok(())
    }
}

impl Decodable for RawTx {
    /// Generic layout per spec 04: `n32bitVersion`, vin, vout, `nLockTime`,
    /// then `vExtraPayload` (var-bytes) when `version == 3 && tx_type != 0`.
    /// Per-type payload structs (`FutureTx`, `AssetMeta`, …) decode out of
    /// `extra_payload`; types 9/10 have no dedicated struct in spec 04 and
    /// stay as passthrough bytes.
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n32 = d.u32()?;
        let version = n32 & 0xFFFF;
        let tx_type = ((n32 >> 16) & 0xFFFF) as u16;
        let nin = read_varint(d)?;
        if nin > MAX_IO_COUNT {
            return Err(DecodeError::Invalid(format!(
                "unreasonably many inputs ({nin}); max is {MAX_IO_COUNT}"
            )));
        }
        let inputs = (0..nin)
            .map(|_| TxIn::decode(d))
            .collect::<Result<Vec<_>, _>>()?;
        let nout = read_varint(d)?;
        if nout > MAX_IO_COUNT {
            return Err(DecodeError::Invalid(format!(
                "unreasonably many outputs ({nout}); max is {MAX_IO_COUNT}"
            )));
        }
        let outputs = (0..nout)
            .map(|_| TxOut::decode(d))
            .collect::<Result<Vec<_>, _>>()?;
        let nlocktime = d.u32()?;
        let extra_payload = if version == 3 && tx_type != 0 {
            let n = read_varint(d)?;
            if n as usize > d.remaining() {
                return Err(DecodeError::Invalid(format!(
                    "extra payload length {n} exceeds remaining {} bytes",
                    d.remaining()
                )));
            }
            d.bytes(n as usize)?.to_vec()
        } else {
            Vec::new()
        };
        Ok(RawTx {
            version,
            tx_type,
            inputs,
            outputs,
            nlocktime,
            extra_payload,
        })
    }
}

/// Coinbase v2 extra payload (`CbTx`, spec 04 type 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoinbaseV2 {
    /// CbTx version (u16, currently 1).
    pub version: u16,
    /// The block height being minted into.
    pub height: i32,
    /// Merkle root of the smartnode list at this block.
    pub merkle_root_mnlist: Hash256,
    /// Merkle root of the active quorums at this block.
    pub merkle_root_quorums: Hash256,
}

impl Encodable for CoinbaseV2 {
    /// Wire layout: u16 version, i32 height, two 32-byte roots (stored
    /// byte order), exactly as Core `CCbTx` serializes (`cbtx.h`).
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.u16(self.version);
        e.i32(self.height);
        e.raw(self.merkle_root_mnlist.as_bytes());
        e.raw(self.merkle_root_quorums.as_bytes());
        Ok(())
    }
}

impl Decodable for CoinbaseV2 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = d.u16()?;
        let height = d.i32()?;
        let merkle_root_mnlist = Hash256::decode(d)?;
        let merkle_root_quorums = Hash256::decode(d)?;
        Ok(Self {
            version,
            height,
            merkle_root_mnlist,
            merkle_root_quorums,
        })
    }
}

/// A future (type 7, `CFutureTx`; spec 05 / spec 04 §3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FutureTx {
    /// Version u16 (=1).
    pub version: u16,
    /// Block-count maturity trigger (`-1` disables).
    pub maturity: i32,
    /// Seconds lock-time trigger (`-1` disables).
    pub lock_time: i32,
    /// Index of the locked output.
    pub lock_output_index: u16,
    /// Special fee in whole RTM (must equal spork 22 when active).
    pub fee: u16,
    /// Whether the destination may update the future.
    pub updatable_by_destination: bool,
    /// Cross-chain type (u16; 0 = same-chain).
    pub ex_chain_type: u16,
    /// External payout script (raw script bytes).
    pub external_payout_script: Vec<u8>,
    /// External transaction id (cross-chain case).
    pub external_txid: Txid,
    /// Confirmations of the external tx (cross-chain case).
    pub external_confirmations: u16,
    /// `CalcTxInputsHash`: SHA256d over every `vin[i].prevout` in order.
    pub inputs_hash: Hash256,
}

impl Encodable for FutureTx {
    /// Spec 04 §3.5 field order (see the struct docs).
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.u16(self.version);
        e.i32(self.maturity);
        e.i32(self.lock_time);
        e.u16(self.lock_output_index);
        e.u16(self.fee);
        e.u8(u8::from(self.updatable_by_destination));
        e.u16(self.ex_chain_type);
        write_csize(e, self.external_payout_script.len() as u64);
        e.raw(&self.external_payout_script);
        e.raw(self.external_txid.as_bytes());
        e.u16(self.external_confirmations);
        e.raw(self.inputs_hash.as_bytes());
        Ok(())
    }
}

impl Decodable for FutureTx {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = d.u16()?;
        let maturity = d.i32()?;
        let lock_time = d.i32()?;
        let lock_output_index = d.u16()?;
        let fee = d.u16()?;
        let updatable_by_destination = d.u8()? != 0;
        let ex_chain_type = d.u16()?;
        let n = read_varint(d)?;
        let external_payout_script = d.bytes(n as usize)?.to_vec();
        let external_txid = Txid::from_stored(d.fixed::<32>()?);
        let external_confirmations = d.u16()?;
        let inputs_hash = Hash256::from_stored(d.fixed::<32>()?);
        Ok(FutureTx {
            version,
            maturity,
            lock_time,
            lock_output_index,
            fee,
            updatable_by_destination,
            ex_chain_type,
            external_payout_script,
            external_txid,
            external_confirmations,
            inputs_hash,
        })
    }
}

/// `CalcTxInputsHash` — SHA256d over every serialized prevout in order
/// (spec 04 §3.5): each prevout contributes its 32-byte txid (wire order)
/// followed by the 4-byte little-endian vout.
///
/// Returns Core's internal (wire) bytes (AGENTS.md rule 7) — the exact
/// `uint256` a node writes into a special-tx payload's `inputsHash` field
/// (see `type7_future.json`); the display form is reversed.
pub fn inputs_hash(vins: &[TxIn]) -> Hash256 {
    let mut buf = Vec::with_capacity(vins.len() * 36);
    for vin in vins {
        buf.extend_from_slice(vin.prev_out.txid.as_bytes());
        buf.extend_from_slice(&vin.prev_out.vout.to_le_bytes());
    }
    Hash256::of(&buf)
}

/// Asset transfer data (`CAssetTransfer`, spec 06): what follows the `rtm`
/// marker in an asset transfer script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetTransfer {
    /// The asset id — the txid (hex string) of the creating NewAsset tx.
    pub asset_id: String,
    /// Whether this is a unique (NFT-like) asset.
    pub is_unique: bool,
    /// The first unique id (present iff `is_unique`).
    pub unique_id: Option<u64>,
    /// Amount in base units (i64; positive = transfer, negative = burn).
    pub amount: i64,
}

impl Encodable for AssetTransfer {
    /// Wire layout: var-string assetId, bool isUnique, [u64 uniqueId],
    /// i64 amount.
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        write_csize(e, self.asset_id.len() as u64);
        e.raw(self.asset_id.as_bytes());
        e.u8(u8::from(self.is_unique));
        if let Some(id) = self.unique_id {
            e.u64(id);
        }
        e.i64(self.amount);
        Ok(())
    }
}

impl Decodable for AssetTransfer {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let n = read_varint(d)?;
        let asset_id = std::str::from_utf8(d.bytes(n as usize)?)
            .map_err(|_| DecodeError::Invalid("asset id is not valid UTF-8".to_string()))?
            .to_string();
        let is_unique = d.u8()? != 0;
        let unique_id = if is_unique { Some(d.u64()?) } else { None };
        let amount = d.i64()?;
        Ok(AssetTransfer {
            asset_id,
            is_unique,
            unique_id,
            amount,
        })
    }
}

/// Asset metadata from the creating NewAsset tx (type 8, spec 06).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetMeta {
    /// Asset name (UTF-8).
    pub name: String,
    /// Decimal places (0–8; constrains `nAmount % 10^(8-decimals)`).
    pub decimals: u8,
    /// Whether the asset is unique.
    pub unique: bool,
}

impl Decodable for AssetMeta {
    /// Head of the CNewAssetTx payload (type 8): u16 version, var-string
    /// name, updatable flag, unique flag, u16 maxMintCount, u8 decimalPoint.
    /// The later fields (referenceHash, fees, addresses, signature) are not
    /// part of the frozen [`AssetMeta`] shape and are left in
    /// [`RawTx::extra_payload`].
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let _version = d.u16()?;
        let n = read_varint(d)?;
        let name = std::str::from_utf8(d.bytes(n as usize)?)
            .map_err(|_| DecodeError::Invalid("asset name is not valid UTF-8".to_string()))?
            .to_string();
        let _updatable = d.u8()?;
        let unique = d.u8()? != 0;
        let _max_mint_count = d.u16()?;
        let decimals = d.u8()?;
        Ok(AssetMeta {
            name,
            decimals,
            unique,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn n32bit_version_combines_fields() {
        let tx = RawTx {
            version: 3,
            tx_type: 7,
            inputs: Vec::new(),
            outputs: Vec::new(),
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        assert_eq!(tx.n32bit_version(), 3 | (7u32 << 16));

        let normal = RawTx {
            version: 2,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: Vec::new(),
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        assert_eq!(normal.n32bit_version(), 2);
    }

    #[test]
    fn hidden_from_filtered_blocks_only_v3_types_above_coinbase() {
        // Core merkleblock.cpp:37-49: allowed = {0..5} for v3; every non-v3
        // tx is always allowed.
        for t in 0u16..=5 {
            let tx = RawTx {
                version: 3,
                tx_type: t,
                inputs: Vec::new(),
                outputs: Vec::new(),
                nlocktime: 0,
                extra_payload: Vec::new(),
            };
            assert!(!tx.hidden_from_filtered_blocks(), "v3 type {t} is allowed");
        }
        for t in [6, 7, 8, 9, 10, 11, 65535] {
            let tx = RawTx {
                version: 3,
                tx_type: t,
                inputs: Vec::new(),
                outputs: Vec::new(),
                nlocktime: 0,
                extra_payload: Vec::new(),
            };
            assert!(tx.hidden_from_filtered_blocks(), "v3 type {t} is hidden");
        }
        // A type-7 future on nVersion 2 (a non-special shape) is NOT hidden.
        let tx = RawTx {
            version: 2,
            tx_type: 7,
            inputs: Vec::new(),
            outputs: Vec::new(),
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        assert!(!tx.hidden_from_filtered_blocks());
    }

    #[test]
    fn tx_type_byte_roundtrip() {
        for t in [
            TxType::Normal,
            TxType::ProReg,
            TxType::ProUpServ,
            TxType::ProUpReg,
            TxType::ProUpRev,
            TxType::Coinbase,
            TxType::QuorumCommitment,
            TxType::Future,
            TxType::NewAsset,
            TxType::UpdateAsset,
            TxType::MintAsset,
        ] {
            assert_eq!(TxType::from_u8(t.to_u8()).unwrap(), t);
        }
        assert!(matches!(TxType::from_u8(11), Err(DecodeError::Invalid(_))));
    }

    #[test]
    fn n32bit_version_16_bit_type_roundtrips_losslessly() {
        // Fuzz regression (P1-G gate smoke): the upper half of n32bitVersion
        // holds Core's `uint16_t` nType. Values above 0xFF must round-trip
        // byte-for-byte, not silently truncate to 8 bits.
        for n32 in [0x0164_0000u32, 0x0100_0003, 0xFFFF_FFFF, 0x00FF_0001] {
            let mut raw = n32.to_le_bytes().to_vec();
            raw.push(0); // zero inputs
            raw.push(0); // zero outputs
            raw.extend_from_slice(&0u32.to_le_bytes()); // nLockTime
            if (n32 & 0xFFFF) == 3 && (n32 >> 16) != 0 {
                raw.push(0); // vExtraPayload: compact size 0
            }
            let mut d = Decoder::new(&raw);
            let tx = RawTx::decode(&mut d).unwrap_or_else(|e| panic!("{n32:#010x}: {e}"));
            assert_eq!(tx.n32bit_version(), n32, "version/type split lost bits");
            let mut e = Encoder::new();
            tx.encode(&mut e).expect("encode");
            assert_eq!(e.finish(), raw, "re-encoded bytes must equal input");
        }
    }

    #[test]
    fn compact_size_rejects_non_canonical_forms() {
        // Fuzz regression (P1-G): widened forms that carry a value the
        // smaller form covers are rejected, mirroring merkle::read_csize —
        // otherwise they re-encode shorter and break byte-exact round trips.
        let read = |b: &[u8]| {
            let mut d = Decoder::new(b);
            read_varint(&mut d)
        };
        assert_eq!(read(&[0x00]).unwrap(), 0);
        assert_eq!(read(&[0xfd, 0xfd, 0x00]).unwrap(), 253); // canonical min
        assert!(matches!(
            read(&[0xfd, 0x00, 0x00]),
            Err(DecodeError::Invalid(_))
        )); // 0xFD form with zero (the fuzzer's input)
        assert!(matches!(
            read(&[0xfe, 0xff, 0xff, 0x00, 0x00]),
            Err(DecodeError::Invalid(_))
        ));
        assert_eq!(read(&[0xfe, 0x00, 0x00, 0x01, 0x00]).unwrap(), 0x10000);
        assert!(matches!(
            read(&[0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00]),
            Err(DecodeError::Invalid(_))
        ));
        assert_eq!(
            read(&[0xff, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]).unwrap(),
            0x1_0000_0000
        );
    }

    /// P6-X162: hashing the received wire bytes directly yields exactly the
    /// id the transaction computes from its own encoding — the premise the
    /// scan path builds on (the id is hashed ONCE on the bytes as they
    /// arrive, then carried). That holds because the decoder accepts only
    /// the canonical serialization: `read_varint` rejects non-canonical
    /// compact-size forms (`compact_size_rejects_non_canonical_forms`), and
    /// `RawTx::decode` leaves no trailing bytes (`corpus_roundtrip_and_txid`
    /// pins `is_finished` for every corpus vector) — so any decodable
    /// payload is byte-identical to its re-encoding. A non-canonical
    /// length prefix is rejected outright; the decoder never accepts a tx
    /// whose re-encoding would differ from the bytes received.
    #[test]
    fn received_wire_bytes_hash_to_the_same_id() {
        let txs = [
            // a plain shape (no extra_payload)
            RawTx {
                version: 1,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Txid::ZERO,
                        vout: 1,
                    },
                    script_sig: vec![1, 2, 3],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![TxOut {
                    value: 0,
                    script: vec![7, 8],
                }],
                nlocktime: 0,
                extra_payload: Vec::new(),
            },
            // a v3 payload shape (extra_payload branch)
            RawTx {
                version: 3,
                tx_type: 8,
                inputs: Vec::new(),
                outputs: vec![TxOut {
                    value: 100_000,
                    script: vec![0x76, 0xA9, 0x14, 0x5A],
                }],
                nlocktime: 100,
                extra_payload: vec![0xAA, 0xBB],
            },
        ];
        for tx in &txs {
            let mut e = Encoder::new();
            tx.encode(&mut e).unwrap();
            let bytes = e.finish();
            let mut d = Decoder::new(&bytes);
            let dec = RawTx::decode(&mut d).unwrap();
            assert!(d.is_finished(), "trailing bytes after decode");
            assert_eq!(dec, *tx);
            // The hash of the bytes as received IS the txid — no re-hash
            // of the body is needed anywhere downstream.
            assert_eq!(Hash256::of(&bytes), dec.txid());
        }
        // Non-canonical compact-size forms are rejected by the decoder, so
        // the premise above cannot be broken from the wire side. Each
        // vector: a u32 n32bitVersion (1, type 0) followed by a non-
        // canonical inputs-length varint.
        for bad in [
            vec![1u8, 0, 0, 0, 0xFD, 0x00, 0x00], // 0xFD form with zero
            vec![1u8, 0, 0, 0, 0xFE, 0xFF, 0xFF, 0x00, 0x00], // 0xFE form with 65535
        ] {
            let mut d = Decoder::new(&bad);
            assert!(
                RawTx::decode(&mut d).is_err(),
                "{bad:x?}: non-canonical length accepted"
            );
        }
    }

    #[test]
    fn tx_shape_carries_v3_payload_fields() {
        let tx = RawTx {
            version: 3,
            tx_type: 8,
            inputs: vec![TxIn {
                prev_out: OutPoint {
                    txid: Txid::ZERO,
                    vout: 1,
                },
                script_sig: vec![1, 2, 3],
                sequence: 0xFFFFFFFF,
            }],
            outputs: vec![TxOut {
                value: 0,
                script: vec![7, 8],
            }],
            nlocktime: 100,
            extra_payload: vec![0xAA, 0xBB],
        };
        assert_eq!(tx.inputs.len(), 1);
        assert_eq!(tx.outputs[0].value, 0);
        assert_eq!(tx.extra_payload, vec![0xAA, 0xBB]);
        assert_eq!(tx, tx.clone());
    }

    /// type5 vector: `extra_payload` (70 bytes) from
    /// `test-vectors/tx/type5_coinbase.json` — decode → re-encode must be
    /// byte-identical, and the fields must equal the vector's recorded
    /// CbTx values.
    #[test]
    fn coinbase_v2_roundtrips_type5_vector() {
        fn hex(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        }
        const EXTRA: &str = "02005403000013308fe197ec9f0e2c4b85bfa9b3db5a3cc0ba9c608d306491c207bfbd7282557679bc552bd570ced8ac5cbdafa61e03ef29463f823b939c533b4a42c71830a5";
        let raw = hex(EXTRA);
        let cb = CoinbaseV2::decode(&mut Decoder::new(&raw)).unwrap();
        assert_eq!(cb.version, 2);
        assert_eq!(cb.height, 852);
        assert_eq!(
            cb.merkle_root_mnlist.to_string(),
            "558272bdbf07c29164308d609cbac03c5adbb3a9bf854b2c0e9fec97e18f3013"
        );
        assert_eq!(
            cb.merkle_root_quorums.to_string(),
            "a53018c7424a3b539c933b823f4629ef031ea6afbd5cacd8ce70d52b55bc7976"
        );
        let mut e = Encoder::new();
        cb.encode(&mut e).unwrap();
        assert_eq!(e.finish(), raw);
        // truncated input must fail cleanly, not panic
        assert!(matches!(
            CoinbaseV2::decode(&mut Decoder::new(&raw[..65])),
            Err(DecodeError::Truncated { .. })
        ));
    }
}

#[cfg(test)]
mod vector_corpus {
    //! Oracle per card P1-B1: every `test-vectors/tx/*.json` file must decode
    //! to a [`RawTx`] that re-encodes byte-identical, whose `txid()` matches
    //! the recorded value, and whose `inputs_hash()` matches the recorded
    //! value where present.
    use super::*;

    fn hex_decode(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0, "odd-length hex: {s}");
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Extract a string field (`"key": "value"`) from a vector file without a
    /// JSON dependency (rl-primitives is zero-dep by design). Vector files
    /// are machine-written; values contain no escapes.
    fn json_hex_field(text: &str, key: &str) -> Option<String> {
        let pat = format!("\"{key}\"");
        let rest = &text[text.find(&pat)? + pat.len()..];
        let colon = rest.find(':')?;
        let v = rest[colon + 1..].trim_start();
        let v = v.strip_prefix('"')?;
        let end = v.find('"')?;
        Some(v[..end].to_string())
    }

    #[test]
    fn corpus_roundtrip_and_txid() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/tx");
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.retain(|p| p.extension().is_some_and(|e| e == "json"));
        paths.sort();
        for path in &paths {
            let fname = path.file_name().unwrap().to_string_lossy().into_owned();
            let text =
                std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {fname}: {e}"));
            let raw_hex =
                json_hex_field(&text, "raw_hex").unwrap_or_else(|| panic!("{fname}: no raw_hex"));
            let raw = hex_decode(&raw_hex);

            let mut d = Decoder::new(&raw);
            let tx = RawTx::decode(&mut d).unwrap_or_else(|e| panic!("{fname}: decode: {e}"));
            assert!(
                d.is_finished(),
                "{fname}: {} trailing bytes after decode",
                d.remaining()
            );

            let mut e = Encoder::new();
            tx.encode(&mut e)
                .unwrap_or_else(|e| panic!("{fname}: re-encode: {e}"));
            assert_eq!(e.finish(), raw, "{fname}: re-encoded bytes differ");

            if let Some(recorded) = json_hex_field(&text, "txid") {
                // The corpus stores the display-reversed SHA256d digest — the
                // same string `raptoreumd` reports via RPC (verified live
                // 2026-10-27 against develop@458a069); `Display` emits
                // exactly that string for a stored (internal-order) hash.
                assert_eq!(tx.txid().to_string(), recorded, "{fname}: txid mismatch");
            }
            if let Some(recorded) = json_hex_field(&text, "inputs_hash") {
                assert_eq!(
                    inputs_hash(&tx.inputs).to_string(),
                    recorded,
                    "{fname}: inputs_hash mismatch"
                );
            }
            println!("{fname}: ok (type {})", tx.tx_type);
        }
        // Existing 7 (P0-07: type0 + protx types 1-6) + 5 new (P1-B1:
        // type 7/8/9/10 + asset transfer).
        assert!(
            paths.len() >= 12,
            "expected >= 12 vector files, found {}",
            paths.len()
        );
    }

    #[test]
    fn future_payload_roundtrip_from_vector() {
        // Decode the type-7 payload struct out of the captured vector.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/tx/type7_future.json");
        let text =
            std::fs::read_to_string(&dir).unwrap_or_else(|e| panic!("read type7 vector: {e}"));
        let raw = hex_decode(&json_hex_field(&text, "raw_hex").unwrap());
        let mut d = Decoder::new(&raw);
        let tx = RawTx::decode(&mut d).unwrap();
        assert_eq!((tx.version, tx.tx_type), (3, 7));
        let mut pd = Decoder::new(&tx.extra_payload);
        let fut = FutureTx::decode(&mut pd).unwrap();
        assert!(pd.is_finished(), "future payload has trailing bytes");
        let mut pe = Encoder::new();
        fut.encode(&mut pe).unwrap();
        assert_eq!(
            pe.finish(),
            tx.extra_payload,
            "future payload re-encode differs"
        );
        // Replay protection: the payload's inputs_hash covers the vin list.
        assert_eq!(fut.inputs_hash, inputs_hash(&tx.inputs));
        // Same-chain future (regtest capture): no external payout, zero ext txid.
        assert!(fut.external_payout_script.is_empty());
        assert_eq!(fut.external_txid, Txid::ZERO);
        assert_eq!(fut.ex_chain_type, 0);
    }

    #[test]
    fn newasset_metadata_from_vector() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/tx/type8_newasset.json");
        let text =
            std::fs::read_to_string(&dir).unwrap_or_else(|e| panic!("read type8 vector: {e}"));
        let raw = hex_decode(&json_hex_field(&text, "raw_hex").unwrap());
        let mut d = Decoder::new(&raw);
        let tx = RawTx::decode(&mut d).unwrap();
        assert_eq!((tx.version, tx.tx_type), (3, 8));
        let meta = AssetMeta::decode(&mut Decoder::new(&tx.extra_payload)).unwrap();
        assert_eq!(meta.name, "RLVECP1B1");
        assert_eq!(meta.decimals, 2);
        assert!(!meta.unique);
    }

    #[test]
    fn asset_transfer_script_payload_from_vector() {
        // The transferred output's script is P2AHS: OP_DUP OP_HASH160 <20>
        // OP_EQUAL <PUSHDATA1: "rtm@" CAssetTransfer bytes> OP_VERIFY.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/tx/asset_transfer.json");
        let text = std::fs::read_to_string(&dir)
            .unwrap_or_else(|e| panic!("read asset_transfer vector: {e}"));
        let raw = hex_decode(&json_hex_field(&text, "raw_hex").unwrap());
        let mut d = Decoder::new(&raw);
        let tx = RawTx::decode(&mut d).unwrap();
        assert_eq!((tx.version, tx.tx_type), (2, 0));
        let marker: &[u8] = b"rtm";
        let out = tx.outputs.iter().find(|o| {
            let m = o.script.windows(marker.len()).position(|w| w == marker);
            m.is_some()
        });
        let out = out.unwrap();
        let m = out
            .script
            .windows(marker.len())
            .position(|w| w == marker)
            .unwrap();
        let payload = &out.script[m + marker.len()..];
        let at = AssetTransfer::decode(&mut Decoder::new(payload)).unwrap();
        assert_eq!(at.asset_id.len(), 64);
        assert!(!at.is_unique);
        // 1.5 RTM in base units (1e8 per RTM).
        assert_eq!(at.amount, 150_000_000);
        // Re-encode the CAssetTransfer tail identically: len(1) + assetId(64)
        // + isUnique(1) + amount(8) = 74 bytes; the script carries one extra
        // trailing OP_VERIFY (0x75) after the transfer data.
        let mut e = Encoder::new();
        at.encode(&mut e).unwrap();
        let reenc = e.finish();
        assert_eq!(
            reenc,
            &payload[..reenc.len()],
            "asset transfer re-encode differs"
        );
    }
}
