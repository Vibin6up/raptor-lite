//! Asset-issue special-transaction payloads: `CNewAssetTx` (tx type 8) and
//! `CMintAssetTx` (tx type 10), the mint authorization message, and Core's
//! root-asset name rule (ASSET-CREATE-SPEC §1.1, §1.3, §1.4; card P6-AS1).
//!
//! Wire order and widths follow Core `evo/providertx.h` field for field
//! (`CNewAssetTx::SERIALIZE_METHODS` :283-297, `CMintAssetTx` :428-435). Both
//! payloads decode and re-encode byte for byte (golden vectors in
//! `tests/asset_tx_vectors.rs`). Decoding is strict so that holds: a bool byte
//! must be 0 or 1, compact sizes must be canonical, strings must be UTF-8,
//! the payload version must be [`ASSET_PAYLOAD_VERSION`], and
//! [`NewAssetTx::from_payload`] / [`MintAssetTx::from_payload`] refuse
//! trailing bytes (Core `GetTxPayload` requires `ds.empty()`).
//!
//! Hashes hold Core's internal (wire) bytes (AGENTS.md rule 7); only the mint
//! sign string prints one, through [`Hash256::to_display_hex`].

use crate::address::Address;
use crate::encoding::{
    Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder, read_varint, write_csize,
};
use crate::hash::{Hash160, Hash256};
use crate::network::Params;
use crate::tx::Txid;

/// `CNewAssetTx::CURRENT_VERSION` = `CMintAssetTx::CURRENT_VERSION` = 1
/// (providertx.h:254, 418). Core rejects any other version
/// (providertx.cpp:140, 359), so the decoders here refuse it too.
pub const ASSET_PAYLOAD_VERSION: u16 = 1;

/// Shortest root asset name Core accepts (assets.cpp `IsAssetNameValid`).
pub const ROOT_NAME_MIN_LEN: usize = 3;

/// Longest asset name Core accepts (assets.cpp `IsAssetNameValid`).
pub const ROOT_NAME_MAX_LEN: usize = 128;

/// Root names Core reserves: the entries of assets.cpp `rtm_names`
/// (`^RTM$|^RAPTOREUM$|^wRTM$|^WRTM$|^RTMcoin$|^RTMCOIN$`) that can pass the
/// upper-case root pattern. `wRTM` and `RTMcoin` already fail the pattern.
const RESERVED_ROOT_NAMES: [&str; 4] = ["RTM", "RAPTOREUM", "WRTM", "RTMCOIN"];

/// Core's root-asset name rule (assets.cpp:17-27, `IsAssetNameValid(name,
/// true)`): 3 to 128 bytes, every byte in `[A-Z0-9._]`, and not a reserved
/// name (`RTM`, `RAPTOREUM`, `WRTM`, `RTMCOIN`). Core rejects anything else
/// with `bad-assets-name`.
pub fn is_valid_root_name(name: &str) -> bool {
    let len = name.len();
    if !(ROOT_NAME_MIN_LEN..=ROOT_NAME_MAX_LEN).contains(&len) {
        return false;
    }
    let charset_ok = name
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'.' || b == b'_');
    charset_ok && !RESERVED_ROOT_NAMES.contains(&name)
}

/// The sub-asset part of a `CNewAssetTx`, serialized only when `isRoot` is 0
/// (providertx.h:289-295). Wallet-created assets are roots and never carry
/// this; it exists so any type-8 payload decodes and re-encodes exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubAssetLink {
    /// `rootId`: the parent root asset's id string.
    pub root_id: String,
    /// `vchSig`: the root owner's signature (left out of the hash form).
    pub sig: Vec<u8>,
}

/// `CNewAssetTx`: the type-8 payload that creates an asset
/// (providertx.h:252-297). Field order below is the wire order; `isRoot` is
/// written between `collateral_address` and the external-chain fields and is
/// 1 exactly when [`NewAssetTx::sub_asset`] is `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewAssetTx {
    /// `nVersion` (u16 LE); [`ASSET_PAYLOAD_VERSION`].
    pub version: u16,
    /// `name` (compact-size + bytes). Root rule: [`is_valid_root_name`].
    pub name: String,
    /// `updatable` (u8 bool): the owner may update the metadata later.
    pub updatable: bool,
    /// `isUnique` (u8 bool): NFT flag.
    pub is_unique: bool,
    /// `maxMintCount` (u16 LE).
    pub max_mint_count: u16,
    /// `decimalPoint` (u8), 0-8.
    pub decimal_point: u8,
    /// `referenceHash` (compact-size + bytes), at most 128 bytes.
    pub reference_hash: String,
    /// `fee` (u16 LE): special fee in whole RTM (spork 22 asset byte).
    pub fee: u16,
    /// `type` (u8): distribution type, 0 = manual.
    pub distribution_type: u8,
    /// `targetAddress` (20-byte `CKeyID`): where mints go.
    pub target_address: Hash160,
    /// `issueFrequency` (u8).
    pub issue_frequency: u8,
    /// `amount` (i64 LE): units per mint in satoshi-style base units
    /// (whole units x 100,000,000).
    pub amount: i64,
    /// `ownerAddress` (20-byte `CKeyID`): the key that signs mints.
    pub owner_address: Hash160,
    /// `collateralAddress` (20-byte `CKeyID`); all zero for type 0.
    pub collateral_address: Hash160,
    /// `rootId` + `vchSig`, present only for a sub-asset (`isRoot` = 0).
    pub sub_asset: Option<SubAssetLink>,
    /// `exChainType` (u16 LE).
    pub ex_chain_type: u16,
    /// `externalPayoutScript` (compact-size + raw script bytes).
    pub external_payout_script: Vec<u8>,
    /// `externalTxid` (32 bytes, wire order).
    pub external_txid: Txid,
    /// `externalConfirmations` (u16 LE).
    pub external_confirmations: u16,
    /// `inputsHash` (32 bytes, wire order): `crate::tx::inputs_hash`.
    pub inputs_hash: Hash256,
}

impl NewAssetTx {
    /// `isRoot`: true when the payload carries no sub-asset link.
    pub fn is_root(&self) -> bool {
        self.sub_asset.is_none()
    }

    /// The payload bytes for `RawTx::extra_payload`.
    pub fn to_payload(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_into(&mut e);
        e.finish()
    }

    /// Decode a whole `extra_payload`; trailing bytes are an error.
    pub fn from_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut d = Decoder::new(payload);
        let tx = Self::decode(&mut d)?;
        expect_finished(&d, "NewAssetTx")?;
        Ok(tx)
    }

    fn encode_into(&self, e: &mut Encoder) {
        e.u16(self.version);
        write_str(e, &self.name);
        e.u8(u8::from(self.updatable));
        e.u8(u8::from(self.is_unique));
        e.u16(self.max_mint_count);
        e.u8(self.decimal_point);
        write_str(e, &self.reference_hash);
        e.u16(self.fee);
        e.u8(self.distribution_type);
        e.raw(self.target_address.as_bytes());
        e.u8(self.issue_frequency);
        e.i64(self.amount);
        e.raw(self.owner_address.as_bytes());
        e.raw(self.collateral_address.as_bytes());
        e.u8(u8::from(self.is_root()));
        if let Some(link) = &self.sub_asset {
            write_str(e, &link.root_id);
            write_csize(e, link.sig.len() as u64);
            e.raw(&link.sig);
        }
        e.u16(self.ex_chain_type);
        write_csize(e, self.external_payout_script.len() as u64);
        e.raw(&self.external_payout_script);
        e.raw(self.external_txid.as_bytes());
        e.u16(self.external_confirmations);
        e.raw(self.inputs_hash.as_bytes());
    }
}

impl Encodable for NewAssetTx {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        self.encode_into(e);
        Ok(())
    }
}

impl Decodable for NewAssetTx {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = read_version(d, "NewAssetTx")?;
        let name = read_str(d, "asset name")?;
        let updatable = bool::decode(d)?;
        let is_unique = bool::decode(d)?;
        let max_mint_count = d.u16()?;
        let decimal_point = d.u8()?;
        let reference_hash = read_str(d, "asset reference hash")?;
        let fee = d.u16()?;
        let distribution_type = d.u8()?;
        let target_address = Hash160::from_stored(d.fixed::<20>()?);
        let issue_frequency = d.u8()?;
        let amount = d.i64()?;
        let owner_address = Hash160::from_stored(d.fixed::<20>()?);
        let collateral_address = Hash160::from_stored(d.fixed::<20>()?);
        let is_root = bool::decode(d)?;
        let sub_asset = if is_root {
            None
        } else {
            let root_id = read_str(d, "asset root id")?;
            let sig = d.var_bytes()?;
            Some(SubAssetLink { root_id, sig })
        };
        let ex_chain_type = d.u16()?;
        let external_payout_script = d.var_bytes()?;
        let external_txid = Txid::from_stored(d.fixed::<32>()?);
        let external_confirmations = d.u16()?;
        let inputs_hash = Hash256::from_stored(d.fixed::<32>()?);
        Ok(NewAssetTx {
            version,
            name,
            updatable,
            is_unique,
            max_mint_count,
            decimal_point,
            reference_hash,
            fee,
            distribution_type,
            target_address,
            issue_frequency,
            amount,
            owner_address,
            collateral_address,
            sub_asset,
            ex_chain_type,
            external_payout_script,
            external_txid,
            external_confirmations,
            inputs_hash,
        })
    }
}

/// `CMintAssetTx`: the type-10 payload that mints an asset's `amount` to its
/// target address (providertx.h:416-435). Wire order: `nVersion`, `assetId`,
/// `fee`, `inputsHash`, `vchSig`; the hash form (`SER_GETHASH`) leaves out
/// `vchSig`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintAssetTx {
    /// `nVersion` (u16 LE); [`ASSET_PAYLOAD_VERSION`].
    pub version: u16,
    /// `assetId` (compact-size + bytes): for a root asset, the 64 lower-case
    /// hex characters of the creating txid in display order
    /// ([`asset_id_for_txid`]).
    pub asset_id: String,
    /// `fee` (u16 LE): special fee in whole RTM.
    pub fee: u16,
    /// `inputsHash` (32 bytes, wire order).
    pub inputs_hash: Hash256,
    /// `vchSig` (compact-size + bytes): the owner's 65-byte compact message
    /// signature over [`mint_sign_string`].
    pub sig: Vec<u8>,
}

impl MintAssetTx {
    /// The payload bytes for `RawTx::extra_payload` (with `vchSig`).
    pub fn to_payload(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_hash_form(&mut e);
        write_csize(&mut e, self.sig.len() as u64);
        e.raw(&self.sig);
        e.finish()
    }

    /// Decode a whole `extra_payload`; trailing bytes are an error.
    pub fn from_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut d = Decoder::new(payload);
        let tx = Self::decode(&mut d)?;
        expect_finished(&d, "MintAssetTx")?;
        Ok(tx)
    }

    /// The `SER_GETHASH` serialization: every field except `vchSig`.
    pub fn hash_form(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_hash_form(&mut e);
        e.finish()
    }

    /// `::SerializeHash(*this)`: SHA256d of [`MintAssetTx::hash_form`], so
    /// independent of `sig`. Its display hex ends the mint sign string.
    pub fn payload_hash(&self) -> Hash256 {
        Hash256::of(&self.hash_form())
    }

    /// The creating txid named by `asset_id` (display-order hex).
    pub fn asset_txid(&self) -> Result<Txid, DecodeError> {
        Txid::from_display_hex(&self.asset_id)
    }

    fn encode_hash_form(&self, e: &mut Encoder) {
        e.u16(self.version);
        write_str(e, &self.asset_id);
        e.u16(self.fee);
        e.raw(self.inputs_hash.as_bytes());
    }
}

impl Encodable for MintAssetTx {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.raw(&self.to_payload());
        Ok(())
    }
}

impl Decodable for MintAssetTx {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let version = read_version(d, "MintAssetTx")?;
        let asset_id = read_str(d, "mint asset id")?;
        let fee = d.u16()?;
        let inputs_hash = Hash256::from_stored(d.fixed::<32>()?);
        let sig = d.var_bytes()?;
        Ok(MintAssetTx {
            version,
            asset_id,
            fee,
            inputs_hash,
            sig,
        })
    }
}

/// A root asset's id: the creating txid as Core prints it (`uint256::GetHex`,
/// 64 lower-case hex characters, display order).
pub fn asset_id_for_txid(txid: &Txid) -> String {
    txid.to_display_hex()
}

/// `CMintAssetTx::MakeSignString` (providertx.cpp:807-822), the message the
/// owner key signs for a mint:
/// `name|owner|target|circulating_supply|payload_hash`, where `owner` and
/// `target` are the P2PKH base58 addresses of the asset's key ids on
/// `params`' chain (`EncodeDestination`), `circulating_supply` is the
/// asset's supply **before** this mint in whole units, printed in decimal
/// (`std::to_string`), and `payload_hash` is
/// [`MintAssetTx::payload_hash`] in display hex (`uint256::ToString`).
pub fn mint_sign_string(
    name: &str,
    owner: &Hash160,
    target: &Hash160,
    circulating_supply: u64,
    mint: &MintAssetTx,
    params: &Params,
) -> String {
    format!(
        "{name}|{}|{}|{circulating_supply}|{}",
        Address::p2pkh(*owner).display(params),
        Address::p2pkh(*target).display(params),
        mint.payload_hash().to_display_hex()
    )
}

fn write_str(e: &mut Encoder, s: &str) {
    write_csize(e, s.len() as u64);
    e.raw(s.as_bytes());
}

fn read_str(d: &mut Decoder, what: &str) -> Result<String, DecodeError> {
    let n = read_varint(d)?;
    let n = usize::try_from(n)
        .map_err(|_| DecodeError::Invalid(format!("{what} length {n} does not fit")))?;
    let bytes = d.bytes(n)?;
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|_| DecodeError::Utf8(format!("{what} is not valid UTF-8")))
}

fn read_version(d: &mut Decoder, what: &str) -> Result<u16, DecodeError> {
    let v = d.u16()?;
    if v != ASSET_PAYLOAD_VERSION {
        return Err(DecodeError::Invalid(format!(
            "{what} payload version {v} (expected {ASSET_PAYLOAD_VERSION})"
        )));
    }
    Ok(v)
}

fn expect_finished(d: &Decoder, what: &str) -> Result<(), DecodeError> {
    if d.is_finished() {
        Ok(())
    } else {
        Err(DecodeError::Invalid(format!(
            "{what} payload has {} trailing bytes",
            d.remaining()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_new_asset() -> NewAssetTx {
        NewAssetTx {
            version: 1,
            name: "AB.C".to_string(),
            updatable: true,
            is_unique: false,
            max_mint_count: 0x0302,
            decimal_point: 4,
            reference_hash: "Q".to_string(),
            fee: 0x0605,
            distribution_type: 7,
            target_address: Hash160::from_stored([0x11; 20]),
            issue_frequency: 8,
            amount: 0x0102_0304_0506_0708,
            owner_address: Hash160::from_stored([0x22; 20]),
            collateral_address: Hash160::from_stored([0x33; 20]),
            sub_asset: None,
            ex_chain_type: 0x0a09,
            external_payout_script: vec![0x51],
            external_txid: Txid::from_stored([0x44; 32]),
            external_confirmations: 0x0c0b,
            inputs_hash: Hash256::from_stored([0x55; 32]),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Every field at its Core position and width (providertx.h:285-297),
    /// with distinct values so a swapped pair or a wrong width shows.
    #[test]
    fn new_asset_wire_layout_is_cores_field_order() {
        let got = hex(&sample_new_asset().to_payload());
        let want = [
            "0100",             // nVersion u16
            "0441422e43",       // name: compact size 4, "AB.C"
            "01",               // updatable
            "00",               // isUnique
            "0203",             // maxMintCount u16
            "04",               // decimalPoint
            "0151",             // referenceHash: compact size 1, "Q"
            "0506",             // fee u16
            "07",               // type
            &"11".repeat(20),   // targetAddress
            "08",               // issueFrequency
            "0807060504030201", // amount i64
            &"22".repeat(20),   // ownerAddress
            &"33".repeat(20),   // collateralAddress
            "01",               // isRoot (so no rootId / vchSig)
            "090a",             // exChainType u16
            "0151",             // externalPayoutScript: compact size 1, OP_1
            &"44".repeat(32),   // externalTxid
            "0b0c",             // externalConfirmations u16
            &"55".repeat(32),   // inputsHash
        ]
        .concat();
        assert_eq!(got, want);
        assert_eq!(
            NewAssetTx::from_payload(&hex_bytes(&want)).unwrap(),
            sample_new_asset()
        );
    }

    #[test]
    fn sub_asset_link_sits_after_is_root_and_round_trips() {
        let mut tx = sample_new_asset();
        tx.sub_asset = Some(SubAssetLink {
            root_id: "ab".to_string(),
            sig: vec![0xee, 0xff],
        });
        let p = tx.to_payload();
        let root = sample_new_asset().to_payload();
        // Same up to isRoot, which is now 0, then rootId and vchSig.
        let cut = root.len() - (2 + 2 + 32 + 2 + 32);
        assert_eq!(p[..cut - 1], root[..cut - 1]);
        assert_eq!(hex(&p[cut - 1..cut + 6]), "0002616202eeff");
        assert_eq!(NewAssetTx::from_payload(&p).unwrap(), tx);
        assert!(!tx.is_root());
    }

    fn sample_mint() -> MintAssetTx {
        MintAssetTx {
            version: 1,
            asset_id: "ab".repeat(32),
            fee: 100,
            inputs_hash: Hash256::from_stored([0x77; 32]),
            sig: vec![0x1f; 65],
        }
    }

    #[test]
    fn mint_wire_layout_and_hash_form_leave_out_the_sig() {
        let m = sample_mint();
        let hash_form = [
            "0100".to_string(),
            "40".to_string(),
            hex("ab".repeat(32).as_bytes()),
            "6400".to_string(),
            "77".repeat(32),
        ]
        .concat();
        assert_eq!(hex(&m.hash_form()), hash_form);
        assert_eq!(
            hex(&m.to_payload()),
            format!("{hash_form}41{}", "1f".repeat(65))
        );
        assert_eq!(MintAssetTx::from_payload(&m.to_payload()).unwrap(), m);
        let mut other_sig = m.clone();
        other_sig.sig = vec![0x20; 65];
        assert_eq!(other_sig.payload_hash(), m.payload_hash());
        assert_eq!(m.payload_hash(), Hash256::of(&hex_bytes(&hash_form)));
    }

    #[test]
    fn mint_sign_string_is_cores_pipe_form() {
        let m = sample_mint();
        let params = Params::REGTEST;
        let owner = Hash160::from_stored([0x22; 20]);
        let target = Hash160::from_stored([0x11; 20]);
        let s = mint_sign_string("RLTEST.1", &owner, &target, 1000, &m, &params);
        let want = format!(
            "RLTEST.1|{}|{}|1000|{}",
            Address::p2pkh(owner).display(&params),
            Address::p2pkh(target).display(&params),
            m.payload_hash().to_display_hex()
        );
        assert_eq!(s, want);
        // The hash is printed like a txid (byte-reversed), not in wire order.
        let mut reversed = *m.payload_hash().as_bytes();
        reversed.reverse();
        assert!(s.ends_with(&format!("|{}", hex(&reversed))));
        assert!(!s.ends_with(&hex(m.payload_hash().as_bytes())));
    }

    #[test]
    fn decoders_refuse_bad_input() {
        let good = sample_new_asset().to_payload();
        // Trailing byte.
        let mut long = good.clone();
        long.push(0);
        assert!(NewAssetTx::from_payload(&long).is_err());
        // Truncated.
        assert!(NewAssetTx::from_payload(&good[..good.len() - 1]).is_err());
        // Version 0 and 2.
        for v in [0u8, 2] {
            let mut bad = good.clone();
            bad[0] = v;
            assert!(NewAssetTx::from_payload(&bad).is_err(), "version {v}");
        }
        // A bool byte of 2 (updatable sits right after the 4-byte name).
        let mut bad_bool = good.clone();
        bad_bool[2 + 1 + 4] = 2;
        assert!(NewAssetTx::from_payload(&bad_bool).is_err());
        // Non-canonical compact size for the name (0xfd form for 4).
        let mut nc = vec![0x01, 0x00, 0xfd, 0x04, 0x00];
        nc.extend_from_slice(&good[3..]);
        assert!(NewAssetTx::from_payload(&nc).is_err());
        // Non-UTF-8 name.
        let mut utf = good.clone();
        utf[3] = 0xff;
        assert!(matches!(
            NewAssetTx::from_payload(&utf),
            Err(DecodeError::Utf8(_))
        ));
        // Mint: trailing byte and truncated sig.
        let m = sample_mint().to_payload();
        let mut ml = m.clone();
        ml.push(0);
        assert!(MintAssetTx::from_payload(&ml).is_err());
        assert!(MintAssetTx::from_payload(&m[..m.len() - 1]).is_err());
    }

    /// Core assets.cpp:17-27: `^[A-Z0-9._]{3,}$`, 3-128 bytes, minus the
    /// reserved names.
    #[test]
    fn root_name_table() {
        let long_ok = "A".repeat(128);
        let too_long = "A".repeat(129);
        let table: &[(&str, bool)] = &[
            ("ABC", true),
            ("RLTEST.1", true),
            ("A_B.C9", true),
            ("123", true),
            ("...", true),
            ("___", true),
            ("RTMX", true),
            ("XRTM", true),
            ("RAPTOREUMS", true),
            ("WRTMCOIN", true),
            (&long_ok, true),
            (&too_long, false),
            ("AB", false),
            ("", false),
            ("abc", false),
            ("ABc", false),
            ("AB C", false),
            ("AB-C", false),
            ("AB|C", false),
            ("AB/C", false),
            ("ÄBC", false),
            ("ABC\n", false),
            (" ABC", false),
            ("RTM", false),
            ("RAPTOREUM", false),
            ("WRTM", false),
            ("RTMCOIN", false),
            ("wRTM", false),
            ("RTMcoin", false),
        ];
        for (name, want) in table {
            assert_eq!(is_valid_root_name(name), *want, "name {name:?}");
        }
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
