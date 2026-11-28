//! P2PKH transaction building, signing and local re-verification (P3-B3-1;
//! PLAN §6.6).
//!
//! `build` assembles a standard type-0 payment from wallet inputs and signs
//! every input:
//!
//! - inputs are **P2PKH only** — anything else is a typed
//!   [`BuildError::NotP2pkh`] before any key material is touched;
//! - the digest is the legacy sighash
//!   ([`rl_primitives::sighash::legacy_sighash`], `SIGHASH_ALL`) — no FORKID;
//! - signatures are RFC 6979 deterministic, low-S, strict DER
//!   ([`rl_primitives::ecdsa::sign`]);
//! - each `scriptSig` is exactly `<sig‖hashtype> <pubkey>` (two data pushes,
//!   the pubkey in its imported/derived form: 33 bytes compressed, 65 bytes
//!   uncompressed for a WIF imported without the compression flag, P4F-4)
//!   — the shape Core's script engine expects for P2PKH spends.
//!
//! `build_future` adds the type-7 future path (spec 05 §3.5): `nVersion 3`,
//! `nType 7`, and the serialized `CFutureTx` payload (trigger pair, special
//! fee in whole RTM, `inputs_hash`) — the sighash already folds in
//! `vExtraPayload`, so there is no separate future signing path.
//!
//! `build_asset` adds the asset-transfer path (spec 06 §3.6): asset coins
//! (full asset script as `prev_script`) plus RTM fee coins → asset outputs
//! (0 RTM) and an RTM change output, locally enforcing Core's four
//! consensus rules (asset outputs carry 0 RTM; per-id input/output sums;
//! unique-range re-appearance; `validateAmount` decimals).
//!
//! `verify_signed` is the local guard B3-2's confirm step refuses on: it
//! re-serializes the tx, re-parses it with `RawTx::decode`, and re-verifies
//! every input signature against the supplied prev-outs. A byte flipped in
//! any scriptSig, a wrong prev script, or an unknown hashtype all fail it.
//!
//! Keys come from the wallet keychain: each [`SpendInput`] carries its key
//! source ([`KeySource`] — a BIP44 [`KeyPath`] `m/44'/coin'/<account>'/<chain>/<index>`,
//! or a WIF-imported key named by its hash160, P4-B5-1), and `build`
//! resolves it — deriving the leaf with [`Keychain::derive_key`] /
//! [`Keychain::pubkey_at`], or looking the imported key up by its pubkey
//! hash. The key must actually spend the input's `scriptPubKey`
//! (hash160(pubkey) == the script's 20 hash bytes) or the build fails with
//! [`BuildError::KeyDoesNotMatchScript`] /
//! [`BuildError::ImportedKeyDoesNotMatchScript`] — a mismatch would
//! otherwise produce an unspendable tx. `sign_input` is the key-level core
//! of the same path, exposed for direct-key flows (imported keys) and for
//! the `test-vectors/sighash/` corpus re-sign.
//!
//! Secrets never appear in errors, logs, or `Debug` output (AGENTS.md rule 8):
//! every [`BuildError`] variant names indices, paths, or policy words — never
//! key bytes. Hashes inside errors are fine (not secret material).
//!
//! Byte order (AGENTS.md rule 7): the sighash digest holds Core's internal
//! (wire) bytes, so `hash.as_bytes()` goes straight to
//! [`rl_primitives::ecdsa::sign`] / `verify` — no reversal anywhere.

use std::collections::BTreeMap;

use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::script::Script;
use rl_primitives::sighash::SighashFlags;
use rl_primitives::sighash::legacy_sighash;
use rl_primitives::tx::{
    AssetMeta, AssetTransfer, FutureTx, OutPoint, RawTx, TxIn, TxOut, TxType, Txid, inputs_hash,
};
use secp256k1::{PublicKey, SecretKey};

use crate::keys::derivation::Keychain;
use crate::keys::errors::KeyError;
use crate::keys::imported::ImportedAccount;

use rl_primitives::ecdsa::EcdsaError;

pub mod asset_issue;

/// Wire hashtype for SIGHASH_ALL (Core `script.h` numerics; the frozen
/// `SighashFlags` constants are internal ordinals).
const SIGHASH_ALL_WIRE: u8 = 0x01;

/// BIP144+ final sequence: the input is not subject to relative locktime.
const FINAL_SEQUENCE: u32 = 0xFFFF_FFFF;

/// Core's default `nVersion` for new transactions (`CTransaction` ctor).
const DEFAULT_VERSION: u32 = 2;

/// `nVersion` of special transactions: Core's `SendMoney`/`CreateTransaction`
/// sets `txNew.nVersion = 3` for every special type, futures included
/// (wallet.cpp:4261, 458a069).
const FUTURE_VERSION: u32 = 3;

/// The trigger pair and special fee of a type-7 future (spec 05 §3.5) —
/// the `CFutureTx` creation fields of Core's `SendMoney` path
/// (wallet.cpp:4263-4267) and `createrawtransaction`
/// (rawtransaction_util.cpp:141-169).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FutureParams {
    /// Block-count maturity trigger; `-1` disables it (Core `maturity`).
    pub maturity: i32,
    /// Seconds lock-time trigger; `-1` disables it (Core `lockTime`).
    pub lock_time: i32,
    /// The special fee in whole RTM (`fee × COIN` satoshi) — the caller's
    /// spork-22 value (Core `getFutureFees`, fee.cpp:25). The wallet cannot
    /// read sporks, so the value is a parameter.
    pub fee: u16,
}

/// A BIP44 key path in the wallet keychain:
/// `m/{44'}/{coin'}/{account'}/{chain}/{index}` (coin type is fixed by the
/// keychain's network — `Params::bip44_coin_type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyPath {
    /// The BIP44 account (wallet 0 by convention).
    pub account: u32,
    /// `false` = external/receive chain (0), `true` = change chain (1).
    pub internal: bool,
    /// The leaf index within the chain.
    pub index: u32,
}

/// Where a [`SpendInput`]'s spending key lives (P4-B5-1, Fable F11): a
/// BIP44 leaf in the wallet's HD keychain, or a WIF-imported key in the
/// imported pseudo-account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeySource {
    /// A BIP44 leaf in the HD keychain (derived on sign).
    KeyPath(KeyPath),
    /// A WIF-imported key, named by its compressed public key's hash160 —
    /// the 20 bytes of the input's P2PKH `scriptPubKey` (a [`Hash160`] in
    /// Core's internal byte order). Public material only (it is in the
    /// script itself); the key bytes never travel here.
    Imported(Hash160),
}

/// An input the wallet will spend (PLAN §6.6): outpoint + amount + P2PKH
/// `scriptPubKey` + key source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpendInput {
    /// The output being consumed.
    pub outpoint: OutPoint,
    /// The value (satoshi) of the output being consumed — carried for fee
    /// accounting by the caller (B3-2); `build` does not check it.
    pub value: u64,
    /// The P2PKH `scriptPubKey` of that output (25 bytes:
    /// `76 a9 14 <20 hash> 88 ac`).
    pub prev_script: Vec<u8>,
    /// Where the spending key lives (a keychain leaf or an imported key).
    pub key_source: KeySource,
}

/// A previous output an input spends. `prevouts[i]` corresponds positionally
/// to `tx.inputs[i].prev_out`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrevOut {
    /// The spent value (satoshi); unused by P2PKH legacy sighash, carried
    /// for completeness (fee checks live in B3-2).
    pub value: u64,
    /// The spent `scriptPubKey`.
    pub script: Vec<u8>,
}

/// A fully built and signed transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedTx {
    /// The signed tx (every input's `scriptSig` populated).
    pub tx: RawTx,
}

/// Typed build/sign/verify failures. No variant carries key material
/// (AGENTS.md rule 8).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BuildError {
    /// A payment must have at least one input.
    #[error("transaction has no inputs")]
    EmptyInputs,
    /// A payment must have at least one output (Core rejects zero-`vout`
    /// spends).
    #[error("transaction has no outputs")]
    EmptyOutputs,
    /// `lock_output_index` (the future's locked output) does not exist in
    /// the tx's outputs.
    #[error("lock output index {index} out of range ({outputs} outputs)")]
    LockOutputIndex {
        /// The rejected index.
        index: u16,
        /// The number of outputs in the tx.
        outputs: usize,
    },
    /// The input's prev script is not the 25-byte P2PKH shape.
    #[error("input {0}: prev script is not P2PKH")]
    NotP2pkh(usize),
    /// The keychain-derived key's hash160 differs from the prev script's 20
    /// pubkey-hash bytes: signing would produce an unspendable tx.
    #[error(
        "input {index}: key m/44'/{coin}'/{account}'/{chain}/{leaf} does not spend its prev script"
    )]
    KeyDoesNotMatchScript {
        index: usize,
        coin: u32,
        account: u32,
        chain: u8,
        leaf: u32,
    },
    /// `sign_input` was given a public key that is not the secret key's.
    #[error("public key does not match the secret key")]
    KeyPairMismatch,
    /// The input's key source is unavailable in this wallet: a
    /// `KeyPath` input with no HD keychain (a WIF-only wallet), or an
    /// `Imported` input with no imported account.
    #[error("input {0}: key source unavailable (the wallet has no keychain or imported account)")]
    KeySourceUnavailable(usize),
    /// The named imported key's hash160 differs from the prev script's 20
    /// pubkey-hash bytes: signing would produce an unspendable tx.
    #[error("input {index}: imported key (hash160 {pkh}) does not spend its prev script")]
    ImportedKeyDoesNotMatchScript {
        /// The offending input.
        index: usize,
        /// The named key's hash160 (public material — it is in the script).
        pkh: Hash160,
    },
    /// BIP32/BIP44 derivation failed (index ≥ 2³¹, bad seed, …).
    #[error("key derivation failed: {0}")]
    Key(#[from] KeyError),
    /// ECDSA sign/verify failure (malformed DER, high-S, curve check).
    #[error("ecdsa failure: {0}")]
    Ecdsa(#[from] EcdsaError),
    /// ECDSA failure while re-verifying input `index` of the tx.
    #[error("input {index}: {error}")]
    VerifyEcdsa {
        index: usize,
        #[source]
        error: EcdsaError,
    },
    /// A `scriptSig` is not exactly `<data push> <data push>` with no ops.
    #[error("input {0}: scriptSig is not exactly <sig> <pubkey>")]
    BadScriptSig(usize),
    /// The trailing hashtype byte is not a legacy ALL/NONE/SINGLE (+ACP).
    #[error("input {index}: unknown sighash hashtype 0x{hashtype:02x}")]
    BadHashtype { index: usize, hashtype: u8 },
    /// The second push is not a parseable 33/65-byte public key.
    #[error("input {0}: pubkey push is not a valid key")]
    BadPublicKey(usize),
    /// The `scriptSig` pubkey's hash160 differs from the P2PKH prevout's 20
    /// script-hash bytes: the signature is for another key and can never
    /// spend this prevout (the script engine compares the same two hashes
    /// at execution — F12).
    #[error("input {0}: pubkey does not spend the prevout's P2PKH script")]
    PubkeyDoesNotSpendPrevout(usize),
    /// The signature does not verify for its recomputed digest.
    #[error("input {0}: signature does not verify")]
    InvalidSignature(usize),
    /// `prevouts` length does not match the tx's input count.
    #[error("expected {want} prevouts (one per input), got {got}")]
    PrevoutCount { got: usize, want: usize },
    /// Re-serialization + `RawTx::decode` did not round-trip.
    #[error("the serialized transaction does not re-decode")]
    ReDecode,
    /// Encoding the `CFutureTx` payload failed (the fixed 84-byte layout
    /// cannot overflow its buffer — defensive, never expected).
    #[error("future payload encode failed: {0}")]
    PayloadEncode(String),
    /// The input's prev script is neither a 25-byte P2PKH (an RTM fee coin)
    /// nor an asset transfer script with a P2PKH payee prefix.
    #[error("input {0}: prev script is neither P2PKH nor an asset transfer script")]
    NotP2pkhOrAsset(usize),
    /// The asset script in input `index` does not parse as a
    /// `CAssetTransfer` (truncated payload, bad UTF-8 asset id, …).
    #[error("input {index}: asset script does not parse: {reason}")]
    AssetTransferParse {
        /// The rejected input.
        index: usize,
        /// The decode failure (never carries key material).
        reason: String,
    },
    /// An asset output carries RTM: `checkOutput` requires asset outputs to
    /// carry exactly 0 RTM (spec 06 §3.6, "bad-asset-value-outofrange").
    #[error("output {index}: asset output carries {value} RTM (must be 0)")]
    AssetOutputValue {
        /// The rejected output.
        index: usize,
        /// The offending RTM value in satoshi.
        value: u64,
    },
    /// Per asset id, Σ inputs ≠ Σ outputs (`checkAssetsOutputs`, spec 06
    /// §3.6 — "bad-asset-inputs-outputs-mismatch").
    #[error("asset {asset_id}: input total {vin} ≠ output total {vout} base units")]
    AssetSumMismatch {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// Σ input amounts in base units.
        vin: i64,
        /// Σ output amounts in base units.
        vout: i64,
    },
    /// A unique-id range spent by the inputs does not reappear in the
    /// outputs (`checkAssetsOutputs` — "bad-asset-id-inputs-outputs-mismatch";
    /// ranges are compared after `combine_unique_ranges`).
    #[error("asset {asset_id}: unique range [{start}, {end}) does not reappear in the outputs")]
    UniqueRangeMismatch {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// The range's first id.
        start: u64,
        /// One past the range's last id.
        end: u64,
    },
    /// A unique-id range in the outputs was not spent by the inputs (P6-V32,
    /// finding 071: the ranges are compared both ways, after
    /// `combine_unique_ranges`).
    #[error(
        "asset {asset_id}: unique range [{start}, {end}) in the outputs is not spent by the inputs"
    )]
    UniqueRangeNotSpent {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// The range's first id.
        start: u64,
        /// One past the range's last id.
        end: u64,
    },
    /// A transfer amount is zero or negative (P6-V32, finding 071; Core
    /// rejects it — the builder refuses it itself).
    #[error("asset {asset_id}: transfer amount {amount} is not positive")]
    AssetAmountNotPositive {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// The offending amount in base units.
        amount: i64,
    },
    /// The per-asset sum of one side overflows `i64` (P6-V32, finding 071).
    #[error("asset {asset_id}: the transfer amounts overflow")]
    AssetSumOverflow {
        /// The asset id (txid hex, display order).
        asset_id: String,
    },
    /// A unique transfer of an asset whose metadata says it is not unique
    /// (P6-V32, finding 071).
    #[error("asset {asset_id}: a unique transfer of an asset that is not unique")]
    NotUniqueAsset {
        /// The asset id (txid hex, display order).
        asset_id: String,
    },
    /// A transfer that is not marked unique of an asset whose metadata says
    /// it is unique (P6-X01, closing-review finding 113: the converse of
    /// [`BuildError::NotUniqueAsset`]).
    #[error("asset {asset_id}: a plain transfer of an asset that is unique")]
    UniqueAssetNotMarked {
        /// The asset id (txid hex, display order).
        asset_id: String,
    },
    /// A unique transfer carries no unique id (P6-X01, finding 113: never
    /// read as id 0).
    #[error("asset {asset_id}: a unique transfer without a unique id")]
    UniqueIdMissing {
        /// The asset id (txid hex, display order).
        asset_id: String,
    },
    /// A unique transfer's id range runs past `u64::MAX` (P6-X01, finding
    /// 113: never clamped).
    #[error("asset {asset_id}: the unique id range overflows")]
    UniqueRangeOverflow {
        /// The asset id (txid hex, display order).
        asset_id: String,
    },
    /// No decimals were supplied for an asset id — `validateAmount` needs
    /// the asset's metadata (spec 06 §3.6/§6.8), not just the transfer data.
    #[error("asset {asset_id}: no metadata supplied (decimals required by validateAmount)")]
    AssetDecimalsMissing {
        /// The asset id (txid hex, display order).
        asset_id: String,
    },
    /// A transfer amount fails `validateAmount` (src/assets/assets.cpp
    /// @458a069): `decimals > 8`, or the amount is not a multiple of
    /// `10^(8 - decimals)` base units ("bad-assets-transfer-amount").
    #[error("asset {asset_id}: amount {amount} fails validateAmount (decimals {decimals})")]
    BadDecimals {
        /// The asset id (txid hex, display order).
        asset_id: String,
        /// The offending amount in base units.
        amount: i64,
        /// The decimals from the asset's metadata (may be > 8 → invalid).
        decimals: u8,
    },
}

/// Assemble and sign a standard type-0 P2PKH payment.
///
/// Every input must be P2PKH and its keychain leaf must actually spend the
/// prev script; otherwise a typed error is returned before anything is
/// signed. The resulting tx is `nVersion = 2`, `nType = 0`,
/// `nLockTime = 0`, all sequences final (`0xFFFFFFFF`) — Core's defaults for
/// a normal send; type-7 futures use [`build_future`].
///
/// Signatures are computed against the complete tx skeleton (all inputs
/// present, scriptSigs empty), which is exactly the preimage
/// [`rl_primitives::sighash::legacy_sighash`] hashes — other inputs'
/// scriptSigs are blanked by the sighash itself, so the in-place fill is
/// byte-equivalent to Core's `signrawtransactionwithkey` result.
pub fn build(
    inputs: &[SpendInput],
    outputs: &[TxOut],
    keychain: &Keychain,
) -> Result<SignedTx, BuildError> {
    build_with(inputs, outputs, Some(keychain), None)
}

/// [`build`] with explicit key material (P4-B5-1, Fable F11): each input's
/// [`KeySource`] is resolved against the supplied HD keychain and/or the
/// imported pseudo-account — a `KeyPath` input needs the keychain, an
/// `Imported` input needs the account. A WIF-only wallet passes
/// `(None, Some(imported))`, a mixed wallet both, a watch-only wallet
/// `(None, None)` and fails per input with
/// [`BuildError::KeySourceUnavailable`].
pub fn build_with(
    inputs: &[SpendInput],
    outputs: &[TxOut],
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<SignedTx, BuildError> {
    build_impl(
        inputs,
        outputs,
        keychain,
        imported,
        DEFAULT_VERSION,
        TxType::Normal.to_u8() as u16,
        Vec::new(),
    )
}

/// Resolve an input's spending key (P4-B5-1): derive the BIP44 leaf from
/// the keychain, or look up an imported key by its hash160 — and require
/// that the key actually spends the input's 20 pubkey-hash bytes
/// (`prev_pkh`), otherwise the signed tx would be unspendable. Returns the
/// secret plus the public-key serialization to push in the `scriptSig`:
/// 33 bytes for a derived (compressed) leaf, 33 or 65 bytes for an imported
/// key per its WIF flag (P4F-4 — an uncompressed key's prevout hash comes
/// from its 65-byte form, so it must be pushed in that form).
fn key_material_for(
    index: usize,
    key_source: KeySource,
    prev_pkh: &[u8],
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<(SecretKey, Vec<u8>), BuildError> {
    match key_source {
        KeySource::KeyPath(kp) => {
            let kc = keychain.ok_or(BuildError::KeySourceUnavailable(index))?;
            let leaf = kc.derive_key(kp.account, kp.internal, kp.index)?;
            let pubkey = kc.pubkey_at(kp.account, kp.internal, kp.index)?;
            let pkh = hash160(&pubkey.serialize());
            if pkh != prev_pkh {
                return Err(BuildError::KeyDoesNotMatchScript {
                    index,
                    coin: kc.coin_type(),
                    account: kp.account,
                    chain: kp.internal as u8,
                    leaf: kp.index,
                });
            }
            Ok((leaf.private_key, pubkey.serialize().to_vec()))
        }
        KeySource::Imported(pkh) => {
            let acc = imported.ok_or(BuildError::KeySourceUnavailable(index))?;
            if *pkh.as_bytes() != prev_pkh {
                return Err(BuildError::ImportedKeyDoesNotMatchScript { index, pkh });
            }
            // The stored scalar is validated at ingest (decode_wif), so
            // `from_slice` cannot fail here; keep the typed error anyway.
            // The lookup hashes the key in its IMPORTED form (P4F-4): the
            // compressed form of an uncompressed key is a different hash160.
            let key = acc
                .keys()
                .find(|k| Hash160::of(&k.public_key_bytes()) == pkh)
                .ok_or(BuildError::KeySourceUnavailable(index))?;
            let secret = SecretKey::from_slice(key.bytes().as_slice()).map_err(|_| {
                BuildError::Key(KeyError::PrivateKey("stored imported key is malformed"))
            })?;
            Ok((secret, key.public_key_bytes()))
        }
    }
}

/// Skeleton-sign core shared by [`build`], [`build_future`] and
/// [`build_asset`]: assemble the `RawTx` from `version`/`tx_type`/
/// `extra_payload`, check every input is P2PKH with a key that spends its
/// script (keychain leaf or imported key), then sign all inputs in place.
fn build_impl(
    inputs: &[SpendInput],
    outputs: &[TxOut],
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
    version: u32,
    tx_type: u16,
    extra_payload: Vec<u8>,
) -> Result<SignedTx, BuildError> {
    if inputs.is_empty() {
        return Err(BuildError::EmptyInputs);
    }
    if outputs.is_empty() {
        return Err(BuildError::EmptyOutputs);
    }

    let prev_scripts: Vec<Vec<u8>> = inputs.iter().map(|i| i.prev_script.clone()).collect();
    let mut tx = RawTx {
        version,
        tx_type,
        inputs: inputs
            .iter()
            .map(|i| TxIn {
                prev_out: i.outpoint,
                script_sig: Vec::new(),
                sequence: FINAL_SEQUENCE,
            })
            .collect(),
        outputs: outputs.to_vec(),
        nlocktime: 0,
        extra_payload,
    };

    for (index, input) in inputs.iter().enumerate() {
        if !Script::new(input.prev_script.clone()).is_p2pkh() {
            return Err(BuildError::NotP2pkh(index));
        }
        let (secret, pubkey) = key_material_for(
            index,
            input.key_source,
            &input.prev_script[3..23],
            keychain,
            imported,
        )?;
        let sig = sign_input(
            &tx,
            index,
            &prev_script_slices(&prev_scripts),
            &secret,
            &pubkey,
        )?;
        tx.inputs[index].script_sig = sig;
    }

    Ok(SignedTx { tx })
}

/// Serialize the type-7 `CFutureTx` payload (spec 05 §3.5) from the trigger
/// pair, the special fee, the locked output's index, and the tx's final
/// `vins` — a byte-for-byte copy of Core's `CFutureTx` layout
/// (providertx.h:204-225, 458a069):
/// `version 1`, the caller's `maturity`/`lockTime` (`-1` disables a
/// trigger), `lockOutputIndex`, `fee` in whole RTM, `updatableByDestination
/// false`, `exChainType 0`, an empty `externalPayoutScript`, a zero
/// `externalTxid`, `externalConfirmations 0`, and `inputsHash` —
/// `CalcTxInputsHash`, SHA256d over the serialized prevouts
/// (specialtx_utilities.h:108-110). Core's wallet sets the same defaults
/// (wallet.cpp:4258-4286); the RPC path fills them per request
/// (rawtransaction_util.cpp:141-183).
///
/// `inputs_hash` depends only on the prev-outs, so the result is identical
/// whether the `vins` are signed or not. Fixed 84-byte layout.
pub fn future_payload(
    params: &FutureParams,
    lock_output_index: u16,
    vins: &[TxIn],
) -> Result<Vec<u8>, BuildError> {
    let payload = FutureTx {
        version: 1,
        maturity: params.maturity,
        lock_time: params.lock_time,
        lock_output_index,
        fee: params.fee,
        updatable_by_destination: false,
        ex_chain_type: 0,
        external_payout_script: Vec::new(),
        external_txid: Txid::ZERO,
        external_confirmations: 0,
        inputs_hash: inputs_hash(vins),
    };
    let mut e = Encoder::new();
    payload
        .encode(&mut e)
        .map_err(|e| BuildError::PayloadEncode(e.to_string()))?;
    Ok(e.finish())
}

/// Assemble and sign a type-7 future (spec 05 §3.5, §6.7): `nVersion 3`,
/// `nType 7`, `nLockTime 0`, and the `CFutureTx` payload locking
/// `outputs[lock_output_index]` with the trigger pair and the special fee
/// ([`future_payload`]). Core's wallet builds the same shape
/// (wallet.cpp:4258-4286); the RPC path points `lockOutputIndex` at the
/// future's destination output (rawtransaction_util.cpp:160) — pass that
/// index here.
///
/// An out-of-range `lock_output_index` fails with
/// [`BuildError::LockOutputIndex`] before any key material is touched;
/// inputs are otherwise checked exactly as in [`build`] (P2PKH + key match).
/// The miner fee on top of `fee × COIN` is the caller's sizing decision —
/// [`crate::coinselect::select_future`] sizes it on the full tx including
/// the payload bytes (spec 05 §3.5, `checkSpecialTxFee`).
///
/// No separate signing path: `legacy_sighash` already folds in
/// `vExtraPayload`, so `sign_input` signs type-7 inputs unchanged.
pub fn build_future(
    inputs: &[SpendInput],
    outputs: &[TxOut],
    lock_output_index: u16,
    params: &FutureParams,
    keychain: &Keychain,
) -> Result<SignedTx, BuildError> {
    build_future_with(
        inputs,
        outputs,
        lock_output_index,
        params,
        Some(keychain),
        None,
    )
}

/// [`build_future`] with explicit key material (P4-B5-1): see
/// [`build_with`] for the `keychain`/`imported` argument contract.
pub fn build_future_with(
    inputs: &[SpendInput],
    outputs: &[TxOut],
    lock_output_index: u16,
    params: &FutureParams,
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<SignedTx, BuildError> {
    if (lock_output_index as usize) >= outputs.len() {
        return Err(BuildError::LockOutputIndex {
            index: lock_output_index,
            outputs: outputs.len(),
        });
    }
    let payload = future_payload(
        params,
        lock_output_index,
        &inputs
            .iter()
            .map(|i| TxIn {
                prev_out: i.outpoint,
                script_sig: Vec::new(),
                sequence: FINAL_SEQUENCE,
            })
            .collect::<Vec<_>>(),
    )?;
    build_impl(
        inputs,
        outputs,
        keychain,
        imported,
        FUTURE_VERSION,
        TxType::Future.to_u8() as u16,
        payload,
    )
}

/// Assemble and sign an asset transfer (spec 06 §3.6): asset coins
/// (`prev_script` is the full asset script — the 25-byte P2PKH prefix plus
/// the `OP_ASSET_ID` payload) and RTM fee coins (plain P2PKH) → asset
/// outputs (0 RTM) plus an RTM change output.
///
/// Before any key material is touched, the four consensus rules Core's
/// `CheckTxInputs` would otherwise reject the broadcast on
/// (src/consensus/tx_verify.cpp @458a069) are checked locally:
///
/// 1. every asset output carries 0 RTM (`checkOutput`,
///    "bad-asset-value-outofrange");
/// 2. per asset id, Σ inputs == Σ outputs (`checkAssetsOutputs`,
///    "bad-asset-inputs-outputs-mismatch");
/// 3. unique-id ranges spent by the inputs reappear exactly in the outputs,
///    and every output range was spent (P6-V32: compared both ways)
///    ("bad-asset-id-inputs-outputs-mismatch" — both sides are compared
///    after [`crate::coinselect::combine_unique_ranges`], the port of
///    Core's `combineUniqueIdPairs`);
/// 4. every transfer amount is positive (P6-V32), a unique transfer names a
///    unique asset, and passes `validateAmount` (src/assets/assets.cpp
///    @458a069): `decimals ≤ 8` and `amount % 10^(8 - decimals) == 0`. The
///    decimals come from `meta` — the caller's resolved metadata keyed by
///    asset id (spec 06 §6.8); an id with no entry fails, because an asset
///    amount cannot be validated without its metadata.
///
/// Each input's key must spend its prev script (for an asset input, the
/// script's 25-byte P2PKH prefix — anything else is
/// [`BuildError::NotP2pkhOrAsset`]) or the build fails with
/// [`BuildError::KeyDoesNotMatchScript`]. The result is a plain `nVersion
/// 2`, `nType 0`, `nLockTime 0` tx — Core treats a transfer as a normal tx
/// (only create/mint/update are types 8–10) — signed exactly like [`build`].
pub fn build_asset(
    inputs: &[SpendInput],
    outputs: &[TxOut],
    meta: &BTreeMap<String, AssetMeta>,
    keychain: &Keychain,
) -> Result<SignedTx, BuildError> {
    build_asset_with(inputs, outputs, meta, Some(keychain), None)
}

/// [`build_asset`] with explicit key material (P4-B5-1): see
/// [`build_with`] for the `keychain`/`imported` argument contract.
pub fn build_asset_with(
    inputs: &[SpendInput],
    outputs: &[TxOut],
    meta: &BTreeMap<String, AssetMeta>,
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<SignedTx, BuildError> {
    if inputs.is_empty() {
        return Err(BuildError::EmptyInputs);
    }
    if outputs.is_empty() {
        return Err(BuildError::EmptyOutputs);
    }

    // Parse the transfer data on both sides; an asset input must carry a
    // P2PKH payee prefix (the bytes the key signs against).
    let mut vin: Vec<Option<AssetTransfer>> = Vec::with_capacity(inputs.len());
    for (index, input) in inputs.iter().enumerate() {
        let sc = Script::new(input.prev_script.clone());
        if sc.is_asset_script() {
            asset_pkh_prefix(&sc, index)?;
            vin.push(Some(sc.asset_transfer().map_err(|e| {
                BuildError::AssetTransferParse {
                    index,
                    reason: e.to_string(),
                }
            })?));
        } else if sc.is_p2pkh() {
            vin.push(None); // an RTM fee coin
        } else {
            return Err(BuildError::NotP2pkhOrAsset(index));
        }
    }
    let mut vout: Vec<Option<AssetTransfer>> = Vec::with_capacity(outputs.len());
    for (index, out) in outputs.iter().enumerate() {
        let sc = Script::new(out.script.clone());
        if sc.is_asset_script() {
            // Rule 1: asset outputs carry 0 RTM.
            if out.value != 0 {
                return Err(BuildError::AssetOutputValue {
                    index,
                    value: out.value,
                });
            }
            vout.push(Some(sc.asset_transfer().map_err(|e| {
                BuildError::AssetTransferParse {
                    index,
                    reason: e.to_string(),
                }
            })?));
        } else {
            vout.push(None); // RTM output (or a foreign script — not this wallet's concern)
        }
    }

    // Rule 4: validateAmount on every transfer, from the caller's metadata.
    for t in vin.iter().flatten() {
        check_amount(t, meta)?;
    }
    for t in vout.iter().flatten() {
        check_amount(t, meta)?;
    }

    // Rule 2: per asset id, Σ inputs == Σ outputs.
    // P6-V32 (finding 071): checked sums — an overflow is a typed error.
    let mut sums: BTreeMap<String, [i64; 2]> = BTreeMap::new();
    for (side, transfers) in [(0usize, &vin), (1, &vout)] {
        for t in transfers.iter().flatten() {
            let sum = &mut sums.entry(t.asset_id.clone()).or_insert([0; 2])[side];
            *sum = sum
                .checked_add(t.amount)
                .ok_or_else(|| BuildError::AssetSumOverflow {
                    asset_id: t.asset_id.clone(),
                })?;
        }
    }
    for (asset_id, [vin_sum, vout_sum]) in &sums {
        if vin_sum != vout_sum {
            return Err(BuildError::AssetSumMismatch {
                asset_id: asset_id.clone(),
                vin: *vin_sum,
                vout: *vout_sum,
            });
        }
    }

    // Rule 3: the unique-id ranges spent by the inputs reappear exactly in
    // the outputs (both sides combined first), and no output range is new.
    let vin_ranges = unique_ranges(&vin)?;
    let vout_ranges = unique_ranges(&vout)?;
    for (asset_id, pairs) in &vin_ranges {
        // BOTH sides combined (Core's checkAssetsOutputs combines nVinIds
        // and nVoutIds before comparing, tx_verify.cpp:312-331): two input
        // coins [42,43) + [43,44) combine to [42,44), which one output
        // [42,44) satisfies (P4F-3 — the input side used to stay raw).
        let combined_vin = crate::coinselect::combine_unique_ranges(pairs.clone());
        let combined_vout = vout_ranges
            .get(asset_id)
            .map(|p| crate::coinselect::combine_unique_ranges(p.clone()));
        for &(start, end) in &combined_vin {
            let hit = combined_vout
                .as_deref()
                .is_some_and(|c| c.iter().any(|(s, e)| *s == start && *e == end));
            if !hit {
                return Err(BuildError::UniqueRangeMismatch {
                    asset_id: asset_id.clone(),
                    start,
                    end,
                });
            }
        }
    }
    // P6-V32 (finding 071): and the other way — every output range was
    // spent by the inputs (a range no input had is refused even when the
    // sums balance).
    for (asset_id, pairs) in &vout_ranges {
        let combined_vout = crate::coinselect::combine_unique_ranges(pairs.clone());
        let combined_vin = vin_ranges
            .get(asset_id)
            .map(|p| crate::coinselect::combine_unique_ranges(p.clone()));
        for &(start, end) in &combined_vout {
            let hit = combined_vin
                .as_deref()
                .is_some_and(|c| c.iter().any(|(s, e)| *s == start && *e == end));
            if !hit {
                return Err(BuildError::UniqueRangeNotSpent {
                    asset_id: asset_id.clone(),
                    start,
                    end,
                });
            }
        }
    }

    let prev_scripts: Vec<Vec<u8>> = inputs.iter().map(|i| i.prev_script.clone()).collect();
    let mut tx = RawTx {
        version: 2,
        tx_type: TxType::Normal.to_u8() as u16,
        inputs: inputs
            .iter()
            .map(|i| TxIn {
                prev_out: i.outpoint,
                script_sig: Vec::new(),
                sequence: FINAL_SEQUENCE,
            })
            .collect(),
        outputs: outputs.to_vec(),
        nlocktime: 0,
        extra_payload: Vec::new(),
    };

    for (index, input) in inputs.iter().enumerate() {
        let sc = Script::new(input.prev_script.clone());
        // The payee is bytes 3..23 for both shapes: a P2PKH's standard
        // layout, or the asset script's verified P2PKH prefix.
        let pkh = if !sc.is_asset_script() && !sc.is_p2pkh() {
            return Err(BuildError::NotP2pkhOrAsset(index));
        } else {
            &input.prev_script[3..23]
        };
        let (secret, pubkey) = key_material_for(index, input.key_source, pkh, keychain, imported)?;
        let sig = sign_input(
            &tx,
            index,
            &prev_script_slices(&prev_scripts),
            &secret,
            &pubkey,
        )?;
        tx.inputs[index].script_sig = sig;
    }

    Ok(SignedTx { tx })
}

/// The asset script's first 25 bytes must be a P2PKH frame
/// (`OP_DUP OP_HASH160 <20-byte hash> OP_EQUALVERIFY OP_CHECKSIG`) — the
/// payee the wallet key signs for. `is_asset_script` does not check the
/// prefix; a non-P2PKH payee could not be spent by any key of ours.
fn asset_pkh_prefix(sc: &Script, index: usize) -> Result<(), BuildError> {
    let b = sc.as_bytes();
    if b.len() >= 25
        && b[0] == 0x76
        && b[1] == 0xa9
        && b[2] == 0x14
        && b[23] == 0x88
        && b[24] == 0xac
    {
        Ok(())
    } else {
        Err(BuildError::NotP2pkhOrAsset(index))
    }
}

/// Rule 4 — `validateAmount` (src/assets/assets.cpp @458a069): the asset's
/// decimals come from the caller's resolved metadata; `decimals > 8` is
/// invalid, and the amount must be a multiple of `10^(8 - decimals)` base
/// units.
///
/// P6-V32 (finding 071): a zero or negative amount is refused (Core
/// rejects it; a negative amount could balance the sums of a forged
/// output), and so is a unique transfer of an asset whose metadata says it
/// is not unique.
fn check_amount(t: &AssetTransfer, meta: &BTreeMap<String, AssetMeta>) -> Result<(), BuildError> {
    if t.amount <= 0 {
        return Err(BuildError::AssetAmountNotPositive {
            asset_id: t.asset_id.clone(),
            amount: t.amount,
        });
    }
    let Some(m) = meta.get(&t.asset_id) else {
        return Err(BuildError::AssetDecimalsMissing {
            asset_id: t.asset_id.clone(),
        });
    };
    if t.is_unique && !m.unique {
        return Err(BuildError::NotUniqueAsset {
            asset_id: t.asset_id.clone(),
        });
    }
    // P6-X01 (finding 113): and the converse — a unique asset never moves
    // as a plain (fungible) transfer.
    if !t.is_unique && m.unique {
        return Err(BuildError::UniqueAssetNotMarked {
            asset_id: t.asset_id.clone(),
        });
    }
    let decimals = m.decimals;
    if decimals > 8 || t.amount % 10i64.pow(8 - decimals as u32) != 0 {
        return Err(BuildError::BadDecimals {
            asset_id: t.asset_id.clone(),
            amount: t.amount,
            decimals,
        });
    }
    Ok(())
}

/// One side of the tx's unique-id ranges: per asset id, `[uniqueId,
/// uniqueId + amount / COIN)` for each unique transfer — exactly Core's
/// `checkAssetsOutputs` range construction (src/consensus/tx_verify.cpp
/// @458a069). Non-unique transfers contribute no range. A parsed unique
/// transfer always carries `unique_id` (the wire format writes it when
/// `isUnique` is set).
///
/// P6-X01 (closing-review finding 113): this is a last guard before a
/// signature, so nothing is defaulted or clamped — a unique transfer
/// without an id, a negative count or a range past `u64::MAX` is a typed
/// refusal (the old code read a missing id as id 0 and saturated the end).
fn unique_ranges(
    transfers: &[Option<AssetTransfer>],
) -> Result<BTreeMap<String, Vec<(u64, u64)>>, BuildError> {
    let mut map: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    for t in transfers.iter().flatten() {
        if !t.is_unique {
            continue;
        }
        let start = t.unique_id.ok_or_else(|| BuildError::UniqueIdMissing {
            asset_id: t.asset_id.clone(),
        })?;
        // `check_amount` has refused a non-positive amount (P6-V32), so the
        // count is never negative; a negative one is refused all the same.
        let count = u64::try_from(t.amount / crate::coinselect::ASSET_COIN).map_err(|_| {
            BuildError::AssetAmountNotPositive {
                asset_id: t.asset_id.clone(),
                amount: t.amount,
            }
        })?;
        let end = start
            .checked_add(count)
            .ok_or_else(|| BuildError::UniqueRangeOverflow {
                asset_id: t.asset_id.clone(),
            })?;
        map.entry(t.asset_id.clone())
            .or_default()
            .push((start, end));
    }
    Ok(map)
}

/// Sign one input of `tx` with a direct key pair — the key-level core of
/// [`build`], exposed for non-keychain keys (imported WIFs) and for the
/// `test-vectors/sighash/` corpus re-sign.
///
/// Returns the complete `scriptSig` bytes:
/// `<push(sig ‖ 0x01)> <push(pubkey)>`. `prev_scripts[i]` must carry the
/// scriptPubKey of every input (the precondition of
/// [`rl_primitives::sighash::legacy_sighash`]); only `input_index` is signed
/// (SIGHASH_ALL).
pub fn sign_input(
    tx: &RawTx,
    input_index: usize,
    prev_scripts: &[&[u8]],
    secret: &SecretKey,
    pubkey: &[u8],
) -> Result<Vec<u8>, BuildError> {
    // A mismatched pair would sign with one key and advertise another —
    // the tx would never verify. Fail at build time instead. `pubkey` is
    // the key's serialization in the form its prevout hash comes from:
    // 33-byte compressed or 65-byte uncompressed (P4F-4); either must
    // decode to the point the secret actually is.
    let secp = secp256k1::Secp256k1::signing_only();
    let pk = PublicKey::from_slice(pubkey).map_err(|_| BuildError::KeyPairMismatch)?;
    if secret.public_key(&secp) != pk {
        return Err(BuildError::KeyPairMismatch);
    }
    let digest = legacy_sighash(tx, input_index, prev_scripts, SighashFlags::ALL);
    let der = ecdsa_sign(digest.as_bytes(), secret)?;
    let mut sig = der;
    sig.push(SIGHASH_ALL_WIRE);
    Ok(script_sig(&sig, pubkey))
}

fn ecdsa_sign(digest: &[u8; 32], secret: &SecretKey) -> Result<Vec<u8>, BuildError> {
    rl_primitives::ecdsa::sign(digest, secret).map_err(BuildError::Ecdsa)
}

/// `<push(sig ‖ hashtype)> <push(pubkey)>` — a P2PKH `scriptSig`. Pushes use
/// a single-byte length (the max here is 73 = 72-byte DER + hashtype, under
/// OP_PUSHDATA1's 75) and the pubkey is the key's own serialization — 33
/// bytes compressed or 65 bytes uncompressed (P4F-4).
fn script_sig(sig_with_hashtype: &[u8], compressed_pubkey: &[u8]) -> Vec<u8> {
    debug_assert!(sig_with_hashtype.len() <= 75);
    debug_assert!(compressed_pubkey.len() <= 75);
    let mut out = Vec::with_capacity(2 + sig_with_hashtype.len() + compressed_pubkey.len());
    out.push(sig_with_hashtype.len() as u8);
    out.extend_from_slice(sig_with_hashtype);
    out.push(compressed_pubkey.len() as u8);
    out.extend_from_slice(compressed_pubkey);
    out
}

/// Re-parse `tx` (serialize → `RawTx::decode`) and re-verify every input's
/// signature against `prevouts` (positionally aligned with `tx.inputs`).
///
/// Per input: the prev script must be P2PKH, or an asset-transfer script
/// (a P2PKH prefix carrying the same payee hash at bytes [3..23]); the
/// `scriptSig` must be exactly
/// `<sig ‖ hashtype> <pubkey>` (two data pushes, no ops); the pubkey's hash160
/// must equal the prev script's 20 hash bytes (a signature for another key
/// can never spend the prevout — F12); the hashtype must pass Core's
/// STRICTENC rule — stripping only the ANYONECANPAY bit (0x80) leaves the
/// base in ALL/NONE/SINGLE (reserved bits like 0x41 are refused); the digest
/// is recomputed with
/// [`rl_primitives::sighash::legacy_sighash`] and checked with
/// [`rl_primitives::ecdsa::verify`] (strict DER + low-S policy).
///
/// B3-2's confirm step calls this and refuses the send on any error.
pub fn verify_signed(tx: &RawTx, prevouts: &[PrevOut]) -> Result<(), BuildError> {
    if prevouts.len() != tx.inputs.len() {
        return Err(BuildError::PrevoutCount {
            got: prevouts.len(),
            want: tx.inputs.len(),
        });
    }

    // Re-parse: serialize then decode; the verification runs on the decoded
    // copy, so a tx that does not round-trip the codec fails here.
    let mut e = Encoder::new();
    tx.encode(&mut e).map_err(|_| BuildError::ReDecode)?;
    let raw = e.finish();
    let mut d = Decoder::new(&raw);
    let decoded = RawTx::decode(&mut d).map_err(|_| BuildError::ReDecode)?;
    if !d.is_finished() {
        return Err(BuildError::ReDecode);
    }

    let prev_scripts: Vec<&[u8]> = decoded
        .inputs
        .iter()
        .zip(prevouts)
        .map(|(_, p)| p.script.as_slice())
        .collect();

    for (index, input) in decoded.inputs.iter().enumerate() {
        let prev = Script::new(prevouts[index].script.clone());
        // Both a plain P2PKH and an asset-transfer script carry the payee
        // hash at bytes [3..23] (the asset script is a 25-byte P2PKH prefix
        // plus the OP_ASSET_ID push + OP_DROP tail, which the engine runs as
        // a no-op before OP_CHECKSIG), so both are spendable with the same
        // two-push scriptSig. Anything else is not ours to sign.
        let payee_pkh: Option<&[u8]> = if prev.is_p2pkh() || asset_pkh_prefix(&prev, index).is_ok()
        {
            Some(&prev.as_bytes()[3..23])
        } else {
            None
        };
        let Some(payee_pkh) = payee_pkh else {
            return Err(BuildError::NotP2pkh(index));
        };
        let (sig_with_ht, pubkey_bytes) =
            split_script_sig(&input.script_sig).ok_or(BuildError::BadScriptSig(index))?;
        // F12(a): the pushed pubkey must be the key that owns this prevout —
        // its hash160 must equal the payee's 20 hash bytes (the script
        // engine computes the same comparison at execution).
        if hash160(pubkey_bytes).as_slice() != payee_pkh {
            return Err(BuildError::PubkeyDoesNotSpendPrevout(index));
        }
        // `split_script_sig` only returns pushes of length ≥ 1 (a zero-length
        // push is an opcode and is rejected), so `last` is always `Some`.
        let hashtype = match sig_with_ht.last() {
            Some(b) => *b,
            None => return Err(BuildError::BadScriptSig(index)),
        };
        // F12(b): Core's STRICTENC rule (`IsDefinedHashtypeSignature`,
        // src/script/interpreter.cpp:184-193 @458a069) — strip ONLY the
        // SIGHASH_ANYONECANPAY bit (0x80); the base must be
        // ALL/NONE/SINGLE. The old `& 0x1F` mask let reserved bits through
        // (e.g. 0x41) which Core refuses.
        let base = hashtype & !0x80;
        if !(1..=3).contains(&base) {
            return Err(BuildError::BadHashtype { index, hashtype });
        }
        let flags = SighashFlags::from_bits(hashtype as u32);
        let digest = legacy_sighash(&decoded, index, &prev_scripts, flags);
        let pubk = secp256k1::PublicKey::from_slice(pubkey_bytes)
            .map_err(|_| BuildError::BadPublicKey(index))?;
        let v = rl_primitives::ecdsa::verify(
            digest.as_bytes(),
            &sig_with_ht[..sig_with_ht.len() - 1],
            &pubk,
        );
        if let Err(e) = v {
            // A well-formed-but-wrong signature is the case B3-2 must refuse
            // loudly; the encoding failures stay typed as `VerifyEcdsa`.
            return Err(match e {
                EcdsaError::InvalidSignature => BuildError::InvalidSignature(index),
                other => BuildError::VerifyEcdsa {
                    index,
                    error: other,
                },
            });
        }
    }

    Ok(())
}

/// Split a P2PKH `scriptSig` into `(sig ‖ hashtype bytes, pubkey bytes)`:
/// exactly two data pushes, nothing else (no ops at all).
fn split_script_sig(script_sig: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut rest = script_sig;
    let mut pushes: [&[u8]; 2] = [b"", b""];
    let mut count = 0;
    while !rest.is_empty() && count < 2 {
        let len = rest[0];
        // Any opcode (incl. OP_0) is not a data push; > 0x4B needs OP_PUSHDATA1
        // and is rejected (a P2PKH scriptSig never needs it).
        if len == 0 || len > 0x4B {
            return None;
        }
        rest = &rest[1..];
        if rest.len() < len as usize {
            return None;
        }
        pushes[count] = &rest[..len as usize];
        rest = &rest[len as usize..];
        count += 1;
    }
    (rest.is_empty() && count == 2).then_some((pushes[0], pushes[1]))
}

fn prev_script_slices(prev_scripts: &[Vec<u8>]) -> Vec<&[u8]> {
    prev_scripts.iter().map(Vec::as_slice).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Keychain;
    use rl_primitives::network::Params;

    /// P6-X01 (closing-review finding 113): a unique transfer without an id
    /// is refused — the old code read it as id 0. (The wire format always
    /// writes the id, so only a hand-built value reaches this guard.)
    #[test]
    fn p6_x01_unique_transfer_without_an_id_is_refused() {
        let t = |unique_id| {
            Some(AssetTransfer {
                asset_id: "aa".repeat(32),
                is_unique: true,
                unique_id,
                amount: crate::coinselect::ASSET_COIN,
            })
        };
        let r = unique_ranges(&[t(None)]);
        assert!(
            matches!(r, Err(BuildError::UniqueIdMissing { .. })),
            "{r:?}"
        );
        let ok = unique_ranges(&[t(Some(7))]).expect("an id builds a range");
        assert_eq!(ok.get(&"aa".repeat(32)), Some(&vec![(7, 8)]));
    }

    fn regtest() -> Keychain {
        Keychain::from_seed(&[0x2A; 32], &Params::REGTEST).expect("fixed seed")
    }

    fn p2pkh(pkh: &[u8]) -> Vec<u8> {
        let mut s = vec![0x76, 0xA9, 0x14];
        s.extend_from_slice(pkh);
        s.push(0x88);
        s.push(0xAC);
        s
    }

    fn outpoint(n: u8) -> OutPoint {
        OutPoint {
            txid: rl_primitives::hash::Hash256::of(&[n; 32]),
            vout: 0,
        }
    }

    #[test]
    fn build_signs_and_roundtrips() {
        let kc = regtest();
        let pk = kc.pubkey_at(0, false, 0).expect("leaf");
        let in_script = p2pkh(&hash160(&pk.serialize()));
        let input = SpendInput {
            outpoint: outpoint(1),
            value: 100_0000,
            prev_script: in_script.clone(),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        };
        let pk2 = kc.pubkey_at(0, true, 0).expect("change leaf");
        let outputs = vec![
            TxOut {
                value: 60_0000,
                script: p2pkh(&hash160(&pk2.serialize())),
            },
            TxOut {
                value: 39_0000,
                script: p2pkh(&hash160(&pk.serialize())),
            },
        ];
        let signed = build(&[input], &outputs, &kc).expect("build");
        assert_eq!(signed.tx.version, 2);
        assert_eq!(signed.tx.tx_type, 0);
        assert_eq!(signed.tx.nlocktime, 0);
        // Layout: [L][sig‖ht (L bytes)] [0x21] [33-byte pubkey].
        let ss = &signed.tx.inputs[0].script_sig;
        let l = ss.len();
        assert_eq!(ss[l - 34], 0x21, "pubkey push-length byte");
        assert!(
            (70..=73).contains(&(l - 35)),
            "DER is 70-72 bytes + hashtype"
        );

        // Re-serialize and re-parse.
        let mut e = Encoder::new();
        signed.tx.encode(&mut e).expect("encode");
        let raw = e.finish();
        let mut d = Decoder::new(&raw);
        let decoded = RawTx::decode(&mut d).expect("decode");
        assert!(d.is_finished());
        assert_eq!(decoded, signed.tx);

        // And re-verify.
        let prevouts = vec![PrevOut {
            value: 100_0000,
            script: p2pkh(&hash160(&pk.serialize())),
        }];
        verify_signed(&signed.tx, &prevouts).expect("verify");
    }

    #[test]
    fn verify_rejects_flipped_script_sig_bytes() {
        let kc = regtest();
        let pk = kc.pubkey_at(0, false, 0).expect("leaf");
        let in_script = p2pkh(&hash160(&pk.serialize()));
        let input = SpendInput {
            outpoint: outpoint(2),
            value: 100_0000,
            prev_script: in_script.clone(),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        };
        let outputs = vec![TxOut {
            value: 99_0000,
            script: in_script.clone(),
        }];
        let signed = build(&[input], &outputs, &kc).expect("build");
        let prevouts = vec![PrevOut {
            value: 100_0000,
            script: in_script,
        }];

        let orig = signed.tx.inputs[0].script_sig.clone();
        for i in 0..orig.len() {
            let mut bad = signed.tx.clone();
            bad.inputs[0].script_sig[i] ^= 0xFF;
            let err = verify_signed(&bad, &prevouts).expect_err("flipped byte must fail");
            assert!(
                matches!(
                    err,
                    BuildError::VerifyEcdsa { .. }
                        | BuildError::BadScriptSig(_)
                        | BuildError::BadHashtype { .. }
                        | BuildError::BadPublicKey(_)
                        | BuildError::PubkeyDoesNotSpendPrevout(_)
                        | BuildError::InvalidSignature(_)
                ),
                "flip at {i}: {err:?}"
            );
        }
    }

    #[test]
    fn non_p2pkh_input_is_refused() {
        let kc = regtest();
        let pk = kc.pubkey_at(0, false, 0).expect("leaf");
        // P2SH shape (23 bytes) instead of P2PKH.
        let input = SpendInput {
            outpoint: outpoint(3),
            value: 1_0000,
            prev_script: vec![0xA9, 0x14]
                .into_iter()
                .chain(vec![0u8; 20])
                .chain([0x87])
                .collect(),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        };
        let outputs = vec![TxOut {
            value: 999,
            script: p2pkh(&hash160(&pk.serialize())),
        }];
        assert_eq!(build(&[input], &outputs, &kc), Err(BuildError::NotP2pkh(0)));
    }

    #[test]
    fn key_that_does_not_spend_the_script_is_refused() {
        let kc = regtest();
        // Leaf A's script, but the key path says leaf B.
        let pk_a = kc.pubkey_at(0, false, 0).expect("leaf A");
        let input = SpendInput {
            outpoint: outpoint(4),
            value: 1_0000,
            prev_script: p2pkh(&hash160(&pk_a.serialize())),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 7,
            }),
        };
        let outputs = vec![TxOut {
            value: 999,
            script: p2pkh(&hash160(&pk_a.serialize())),
        }];
        assert!(matches!(
            build(&[input], &outputs, &kc),
            Err(BuildError::KeyDoesNotMatchScript { index: 0, .. })
        ));
    }

    #[test]
    fn sign_input_rejects_mismatched_keypair() {
        let kc = regtest();
        let leaf = kc.derive_key(0, false, 0).expect("leaf");
        let other_pk = kc.pubkey_at(0, false, 1).expect("other");
        let tx = RawTx {
            version: 2,
            tx_type: 0,
            inputs: vec![TxIn {
                prev_out: outpoint(5),
                script_sig: Vec::new(),
                sequence: FINAL_SEQUENCE,
            }],
            outputs: vec![TxOut {
                value: 1,
                script: vec![0x6A],
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        let scripts: Vec<Vec<u8>> = vec![vec![0x76, 0xA9, 0x14]];
        let slices: Vec<&[u8]> = scripts.iter().map(Vec::as_slice).collect();
        assert_eq!(
            sign_input(&tx, 0, &slices, &leaf.private_key, &other_pk.serialize()),
            Err(BuildError::KeyPairMismatch)
        );
    }

    #[test]
    fn verify_rejects_wrong_prev_script_and_wrong_prevout_count() {
        let kc = regtest();
        let pk = kc.pubkey_at(0, false, 0).expect("leaf");
        let in_script = p2pkh(&hash160(&pk.serialize()));
        let input = SpendInput {
            outpoint: outpoint(6),
            value: 100_0000,
            prev_script: in_script.clone(),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        };
        let outputs = vec![TxOut {
            value: 99_0000,
            script: in_script.clone(),
        }];
        let signed = build(&[input], &outputs, &kc).expect("build");

        let wrong = p2pkh(&[0xAB; 20]);
        // F12(a): the pubkey's hash160 must equal the prev script's 20 hash
        // bytes — a wrong prev script is caught there, before ECDSA.
        assert_eq!(
            verify_signed(
                &signed.tx,
                &[PrevOut {
                    value: 100_0000,
                    script: wrong
                }]
            ),
            Err(BuildError::PubkeyDoesNotSpendPrevout(0))
        );
        assert_eq!(
            verify_signed(&signed.tx, &[]),
            Err(BuildError::PrevoutCount { got: 0, want: 1 })
        );
    }

    #[test]
    fn split_script_sig_shape_checks() {
        let good = [0x05u8, 1, 2, 3, 4, 5, 0x01, 0x02];
        let (a, b) = split_script_sig(&good).expect("two pushes");
        assert_eq!(a, &[1, 2, 3, 4, 5]);
        assert_eq!(b, &[0x02]);
        // One push only.
        assert!(split_script_sig(&[0x01, 0x01]).is_none());
        // Trailing garbage after two pushes.
        assert!(split_script_sig(&[0x01, 1, 0x01, 2, 0x01, 3]).is_none());
        // An opcode in the stream.
        assert!(split_script_sig(&[0x00, 0x01, 0x01, 2]).is_none());
        // Truncated push payload.
        assert!(split_script_sig(&[0x05, 1, 2]).is_none());
    }

    #[test]
    fn build_with_imported_key_spend_imported_coin() {
        use crate::keys::imported::ImportedAccount;

        // A WIF-only wallet (Fable F11): no keychain, one imported key.
        let mut imported = ImportedAccount::new();
        imported.ingest(&[0x42; 32], true).expect("ingest");
        let pk = imported.keys().next().expect("key").public_key();
        let in_script = p2pkh(&hash160(&pk.serialize()));
        let input = SpendInput {
            outpoint: outpoint(9),
            value: 100_0000,
            prev_script: in_script.clone(),
            key_source: KeySource::Imported(Hash160::of(&pk.serialize())),
        };
        let outputs = vec![TxOut {
            value: 99_0000,
            script: in_script.clone(),
        }];

        // Without the imported account the key source is unavailable.
        assert_eq!(
            build_with(
                std::slice::from_ref(&input),
                &outputs,
                Some(&regtest()),
                None
            ),
            Err(BuildError::KeySourceUnavailable(0))
        );
        // With it: sign (no keychain needed at all) and re-verify.
        let signed = build_with(&[input], &outputs, None, Some(&imported)).expect("build");
        let prevouts = vec![PrevOut {
            value: 100_0000,
            script: in_script,
        }];
        verify_signed(&signed.tx, &prevouts).expect("verify");
    }

    /// P4F-4: an imported UNCOMPRESSED key spends its own coin — the prevout
    /// hash comes from the 65-byte serialization, the scriptSig pushes that
    /// 65-byte form (0x41), and the signature verifies against the
    /// uncompressed prevout. The same key must NOT spend the COMPRESSED
    /// form's coin: the two hashes differ, so the account holds no key for
    /// the compressed hash and the build refuses it (a signed spend would
    /// fail `OP_EQUALVERIFY` on chain).
    #[test]
    fn build_with_uncompressed_imported_key_spend_uncompressed_coin() {
        use crate::keys::imported::ImportedAccount;

        const C_KEY: [u8; 32] = [0x43; 32];
        let mut imported = ImportedAccount::new();
        imported.ingest(&C_KEY, false).expect("ingest uncompressed");
        let key = imported.keys().next().expect("key");
        let ser = key.public_key_bytes();
        assert_eq!(ser.len(), 65);
        let pkh = Hash160::of(&ser);
        let in_script = p2pkh(pkh.as_bytes());
        let input = SpendInput {
            outpoint: outpoint(11),
            value: 100_0000,
            prev_script: in_script.clone(),
            key_source: KeySource::Imported(pkh),
        };
        let outputs = vec![TxOut {
            value: 99_0000,
            script: in_script.clone(),
        }];
        let signed = build_with(&[input], &outputs, None, Some(&imported)).expect("build");
        // scriptSig = <len> <sig‖hashtype> 0x41 <65-byte key>: the pubkey
        // push length byte is 65 (0x41) — the uncompressed form.
        let ss = &signed.tx.inputs[0].script_sig;
        let sig_len = ss[0] as usize;
        assert_eq!(ss[sig_len + 1], 0x41, "pubkey push length must be 65");
        assert_eq!(ss.len(), sig_len + 1 + 1 + 65);
        let prevouts = vec![PrevOut {
            value: 100_0000,
            script: in_script,
        }];
        verify_signed(&signed.tx, &prevouts).expect("verify");

        // The compressed form's prevout: the stored key's (uncompressed)
        // hash does not cover it — no key available for that script.
        let comp_pkh = Hash160::of(&key.public_key().serialize());
        let comp_input = SpendInput {
            outpoint: outpoint(12),
            value: 100_0000,
            prev_script: p2pkh(comp_pkh.as_bytes()),
            key_source: KeySource::Imported(comp_pkh),
        };
        assert_eq!(
            build_with(&[comp_input], &outputs, None, Some(&imported)),
            Err(BuildError::KeySourceUnavailable(0))
        );
    }

    #[test]
    fn build_with_rejects_imported_key_that_cannot_spend_the_prevout() {
        use crate::keys::imported::ImportedAccount;

        let mut imported = ImportedAccount::new();
        imported.ingest(&[0x7E; 32], true).expect("ingest");
        let named = Hash160::of(
            &imported
                .keys()
                .next()
                .expect("key")
                .public_key()
                .serialize(),
        );
        let other = [0xC3u8; 20];
        let input = SpendInput {
            outpoint: outpoint(10),
            value: 100_0000,
            prev_script: p2pkh(&other),
            key_source: KeySource::Imported(named),
        };
        let outputs = vec![TxOut {
            value: 99_0000,
            script: p2pkh(&other),
        }];
        // The named key's hash160 differs from the prev script's 20 hash
        // bytes — signing it would produce an unspendable tx.
        assert_eq!(
            build_with(&[input], &outputs, None, Some(&imported)),
            Err(BuildError::ImportedKeyDoesNotMatchScript {
                index: 0,
                pkh: named
            })
        );
    }

    #[test]
    fn build_with_keypath_input_refuses_without_keychain() {
        let kc = regtest();
        let pk = kc.pubkey_at(0, false, 0).expect("leaf");
        let script = p2pkh(&hash160(&pk.serialize()));
        let input = SpendInput {
            outpoint: outpoint(11),
            value: 100_0000,
            prev_script: script.clone(),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        };
        let outputs = vec![TxOut {
            value: 99_0000,
            script,
        }];
        // A keychain leaf needs the keychain: a WIF-only wallet has none.
        assert_eq!(
            build_with(&[input], &outputs, None, None),
            Err(BuildError::KeySourceUnavailable(0))
        );
    }
}
