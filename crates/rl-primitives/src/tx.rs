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

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use crate::hash::Hash256;

/// A transaction id (display-reversed 256-bit hash, spec 04).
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
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for OutPoint {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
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
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for TxIn {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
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
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for TxOut {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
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
    /// The transaction type (upper 16 bits of the serialized int32).
    pub tx_type: u8,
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

    /// `SHA256d(serialization)` — the txid (display-reversed).
    pub fn txid(&self) -> Txid {
        unimplemented!()
    }
}

impl Encodable for RawTx {
    /// Full spec 04 layout: n32bitVersion, vin, vout, nLockTime, vExtraPayload
    /// (only when `version == 3 && tx_type != 0`).
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for RawTx {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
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
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for FutureTx {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
    }
}

/// `CalcTxInputsHash` — SHA256d over every serialized prevout in order
/// (spec 04 §3.5).
pub fn inputs_hash(_vins: &[TxIn]) -> Hash256 {
    unimplemented!()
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
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for AssetTransfer {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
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
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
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
