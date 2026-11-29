//! Asset create (tx type 8) and mint (tx type 10) builders, and the
//! self-checks that run on the signed bytes before either is broadcast
//! (ASSET-CREATE-SPEC §1.1, §1.3, §3.2 steps 3-4, §3.3 steps 2-5; card
//! P6-AS3).
//!
//! Both builders follow [`super::build_future_with`]: `nVersion 3`, the
//! special type, the payload with `inputsHash` over the final inputs, and the
//! inputs signed by the shared skeleton signer (the legacy sighash already
//! folds in `vExtraPayload`). Inputs are RTM coins only (an asset coin is
//! refused, spec §6 item 5); the one RTM change output is always present; the
//! special fee (`fee × COIN`) is not an output but part of inputs minus
//! outputs (Core `checkSpecialTxFee`, tx_verify.cpp:50-93).
//!
//! - [`build_new_asset_with`]: a root, manual (type 0), non-unique asset.
//!   A root create carries no payload signature and no special outputs.
//! - [`build_mint_with`]: one asset output (0 RTM, P2PKH(target) plus a
//!   transfer of exactly the asset's `amount`), the change, and the payload
//!   whose `vchSig` is the owner key's compact message signature over
//!   [`mint_sign_string`] (Core `CMintAssetTx::MakeSignString`). `vchSig` is
//!   outside the payload hash, so it is set after the sign string is made
//!   and before the inputs are signed.
//!
//! [`verify_new_asset`] and [`verify_mint`] decode the payload back out of
//! the signed bytes and refuse, with a typed [`IssueError`], anything that
//! could strand an asset or let a non-owner mint (spec §6 items 1, 4, 5).
//! Callers run them on every built tx before it is sent.
//!
//! Owner and target may differ, and the target may lie outside the wallet
//! (the owner, 11-28, Q3). The owner key is an HD leaf or an imported key
//! ([`KeySource`], Q5), resolved the same way as an input's key. The compact
//! signer is a parameter ([`CompactSigner`]): card A2's
//! `rl_primitives::ecdsa::sign_compact` is the product signer.
//!
//! No error carries key material, digests or signatures (AGENTS.md rule 8).

use rl_primitives::amount::{COIN, COIN_I64};
use rl_primitives::asset_tx::{
    ASSET_PAYLOAD_VERSION, MintAssetTx, NewAssetTx, asset_id_for_txid, is_valid_root_name,
    mint_sign_string,
};
use rl_primitives::ecdsa::{EcdsaError, recover_compact, signed_message_digest};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash160;
use rl_primitives::network::Params;
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetTransfer, RawTx, TxIn, TxOut, TxType, Txid, inputs_hash};
use secp256k1::SecretKey;

use super::{
    BuildError, FINAL_SEQUENCE, FUTURE_VERSION, KeySource, PrevOut, SignedTx, SpendInput,
    asset_pkh_prefix, build_impl, key_material_for, verify_signed,
};
use crate::coinselect::DUST_P2PKH;
use crate::keys::derivation::Keychain;
use crate::keys::imported::ImportedAccount;

/// Longest `referenceHash` Core accepts (providertx.cpp:187-216). The A1
/// decoder has no length caps, so [`verify_new_asset`] checks it.
pub const REFERENCE_HASH_MAX_LEN: usize = 128;

/// Most decimals an asset can have (providertx.cpp:187-216).
pub const MAX_DECIMAL_POINT: u8 = 8;

/// Largest amount per mint in whole units (Core's RPC limit,
/// rpcassets.cpp:248; ASSET-CREATE-SPEC §1.4 uses the RPC's limits).
pub const MAX_AMOUNT_UNITS: i64 = 21_000_000_000;

/// The message the owner key signs (and the signature is thrown away) to
/// prove the wallet holds that key before a create is sent (spec §3.2
/// step 4).
const OWNER_CHECK_MESSAGE: &str = "Raptor Lite asset owner key check";

/// The owner key's compact message signer: `(digest, secret, compressed)`
/// to the 65-byte `[header, r, s]` of Core's `CKey::SignCompact` (header
/// `27 + recid`, plus 4 for a compressed key). Card A2's
/// `rl_primitives::ecdsa::sign_compact` is the product signer; `compressed`
/// is true unless the owner is an imported key without the compression flag.
pub type CompactSigner<'a> =
    &'a dyn Fn(&[u8; 32], &SecretKey, bool) -> Result<[u8; 65], EcdsaError>;

/// What the user asked to create (spec §3.2 steps 1-2): the form values, the
/// gated fee, the owner key and the target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewAssetRequest {
    /// The root asset name ([`is_valid_root_name`]).
    pub name: String,
    /// `updatable`: the owner may change the metadata later.
    pub updatable: bool,
    /// `maxMintCount`, 1-65535.
    pub max_mint_count: u16,
    /// `decimalPoint`, 0-8.
    pub decimal_point: u8,
    /// `referenceHash`: empty or at most [`REFERENCE_HASH_MAX_LEN`] bytes.
    pub reference_hash: String,
    /// `amount` per mint in base units: whole units × `COIN`, 1 to
    /// [`MAX_AMOUNT_UNITS`] whole units.
    pub amount: i64,
    /// The special fee in whole RTM: the value the spork-22 fee gate just
    /// returned (1-255). The payload carries it; the self-check compares it.
    pub fee: u16,
    /// The owner key (HD leaf or imported key): it signs every mint and
    /// must be this wallet's.
    pub owner: KeySource,
    /// The target key id: where every mint pays. It may differ from the
    /// owner and may lie outside the wallet.
    pub target: Hash160,
}

/// One mint of an asset this wallet owns (spec §3.3 steps 2-4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MintRequest<'a> {
    /// The wallet's own copy of the creating type-8 tx; its txid is the
    /// asset id and its payload gives the name, owner, target and amount.
    pub creating_tx: &'a RawTx,
    /// The chain's circulating supply before this mint, in whole units
    /// (confirmed mints × `amount / COIN`).
    pub circulating_supply: u64,
    /// The special fee in whole RTM, from the spork-22 fee gate (1-255).
    pub fee: u16,
    /// The owner key; its key id must be the asset's `ownerAddress`.
    pub owner: KeySource,
}

/// Typed asset create/mint build and self-check failures. No variant carries
/// key material, digests or signatures (AGENTS.md rule 8).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IssueError {
    /// Input signing or re-verification failed.
    #[error(transparent)]
    Build(#[from] BuildError),
    /// The name fails Core's root-name rule (`bad-assets-name`).
    #[error("the asset name is not a valid root asset name")]
    BadName,
    /// `referenceHash` is over 128 bytes.
    #[error("the reference is {len} bytes (at most 128)")]
    ReferenceTooLong {
        /// Its length in bytes.
        len: usize,
    },
    /// `decimalPoint` is over 8.
    #[error("decimal point {0} is over 8")]
    BadDecimalPoint(u8),
    /// `maxMintCount` is 0.
    #[error("the number of mints is 0")]
    ZeroMintCount,
    /// The amount per mint is not a whole number of units from 1 to
    /// 21,000,000,000.
    #[error("amount per mint {0} is not 1 to 21,000,000,000 whole units")]
    BadAmount(i64),
    /// The fee is 0 (spork inactive: Core calls it maintenance) or over 255
    /// (more than spork 22's fee byte can say).
    #[error("special fee {0} RTM is not 1 to 255")]
    BadFee(u16),
    /// The target key id is all zero (Core: target must not be null).
    #[error("the target address is empty")]
    NullTarget,
    /// The owner key source is not in this wallet (watch-only, or an
    /// imported key that is not there).
    #[error("the owner key is not available in this wallet")]
    OwnerKeyUnavailable,
    /// An input spends an asset coin; create and mint spend RTM only.
    #[error("input {0} is an asset coin (asset create and mint spend RTM only)")]
    AssetCoinInput(usize),
    /// The RTM change output is missing, below dust, or not plain P2PKH.
    #[error("the RTM change output is missing, below dust, or not a plain P2PKH output")]
    BadChange,
    /// Inputs minus outputs do not cover the special fee.
    #[error(
        "inputs {inputs} sat minus outputs {outputs} sat do not cover the special fee {special} sat"
    )]
    SpecialFeeNotCovered {
        /// Σ input values (satoshi).
        inputs: u128,
        /// Σ output values (satoshi).
        outputs: u128,
        /// `fee × COIN` (satoshi).
        special: u64,
    },
    /// The compact signer failed.
    #[error("the compact signer failed: {0}")]
    Signer(EcdsaError),
    /// The tx is not `nVersion 3` of the expected special type.
    #[error("tx version {version} type {tx_type} (want version 3 type {want})")]
    WrongTxShape {
        /// The tx's `nVersion`.
        version: u32,
        /// The tx's `nType`.
        tx_type: u16,
        /// The expected `nType`.
        want: u16,
    },
    /// The payload (or an asset script) does not decode.
    #[error("the asset payload does not decode: {0}")]
    Payload(String),
    /// `inputsHash` is not `CalcTxInputsHash` of the tx's inputs.
    #[error("inputsHash does not match the tx inputs")]
    InputsHashMismatch,
    /// `ownerAddress` is not the hash160 of the owner key's public key.
    #[error("ownerAddress is not the owner key's address")]
    OwnerMismatch,
    /// A test signature by the owner key does not recover to
    /// `ownerAddress`.
    #[error("a test signature by the owner key does not recover to the owner address")]
    OwnerKeyCheck,
    /// `targetAddress` is not the reviewed target.
    #[error("targetAddress is not the reviewed target")]
    TargetMismatch,
    /// The payload fee is not the gated fee.
    #[error("payload fee {payload} RTM differs from the gated fee {gated} RTM")]
    FeeMismatch {
        /// The payload's `fee`.
        payload: u16,
        /// The gated fee.
        gated: u16,
    },
    /// A payload field differs from the request.
    #[error("payload field {0} differs from the request")]
    FieldMismatch(&'static str),
    /// The payload is not a plain root, manual, non-unique asset.
    #[error("the asset is not a plain root asset: {0}")]
    NotPlainRoot(&'static str),
    /// The create has the wrong number of outputs.
    #[error("the tx has {got} outputs (want {want})")]
    OutputCount {
        /// Outputs found.
        got: usize,
        /// Outputs expected.
        want: usize,
    },
    /// The creating tx is not a type-8 asset create.
    #[error("the creating tx is not an asset create (type 8)")]
    NotACreate,
    /// The owner key is not the asset's `ownerAddress`.
    #[error("the owner key is not this asset's owner")]
    NotAssetOwner,
    /// The mint's `assetId` is not the creating tx's id.
    #[error("the mint names another asset")]
    AssetIdMismatch,
    /// The mint's asset output is not the one Core requires.
    #[error("the mint's asset output is wrong: {0}")]
    MintOutput(&'static str),
    /// The mint's `vchSig` does not recover to the asset's owner over the
    /// sign string (Core `bad-mint-assets-sig`).
    #[error("the mint signature does not recover to the asset's owner")]
    MintSignature,
}

/// The type-8 payload for `req` (table 1.1) over `vins`: version 1, the
/// request's fields, `ownerAddress` = `owner_key_id` (the hash160 of
/// `req.owner`'s public key), type 0, not unique, `issueFrequency` 0, a zero
/// collateral address, root (no sub-asset link), empty external-chain
/// fields, and `inputsHash` = `CalcTxInputsHash(vins)` (independent of the
/// scriptSigs). Public so callers can size the tx before picking coins.
pub fn new_asset_payload(
    req: &NewAssetRequest,
    owner_key_id: Hash160,
    vins: &[TxIn],
) -> NewAssetTx {
    NewAssetTx {
        version: ASSET_PAYLOAD_VERSION,
        name: req.name.clone(),
        updatable: req.updatable,
        is_unique: false,
        max_mint_count: req.max_mint_count,
        decimal_point: req.decimal_point,
        reference_hash: req.reference_hash.clone(),
        fee: req.fee,
        distribution_type: 0,
        target_address: req.target,
        issue_frequency: 0,
        amount: req.amount,
        owner_address: owner_key_id,
        collateral_address: Hash160::ZERO,
        sub_asset: None,
        ex_chain_type: 0,
        external_payout_script: Vec::new(),
        external_txid: Txid::ZERO,
        external_confirmations: 0,
        inputs_hash: inputs_hash(vins),
    }
}

/// The mint's asset output (rpcassets.cpp:603-609): 0 RTM, P2PKH of the
/// asset's `targetAddress` plus a non-unique transfer of exactly the
/// asset's `amount` under `asset_id`. Public so callers can size the tx.
pub fn mint_output(asset: &NewAssetTx, asset_id: &str) -> Result<TxOut, IssueError> {
    let transfer = AssetTransfer {
        asset_id: asset_id.to_string(),
        is_unique: false,
        unique_id: None,
        amount: asset.amount,
    };
    let script = Script::p2pkh_asset_transfer(asset.target_address, &transfer)
        .map_err(|e| IssueError::Payload(e.to_string()))?;
    Ok(TxOut {
        value: 0,
        script: script.as_bytes().to_vec(),
    })
}

/// Assemble and sign a type-8 asset create (spec §3.2 step 3): `nVersion 3`,
/// `nType 8`, the payload of [`new_asset_payload`] with `ownerAddress` taken
/// from `req.owner`'s key, `inputs` (RTM coins only) and the one `change`
/// output. `Σ inputs − change` must cover `req.fee × COIN`; the rest is the
/// miner fee the caller sized.
///
/// Refuses before anything is signed: form values Core would reject, an
/// asset coin input, a change output that is not plain P2PKH at or above
/// dust, an uncovered special fee, or an owner key the wallet does not hold.
/// See [`super::build_with`] for the `keychain`/`imported` contract; the
/// owner key resolves through the same pair. Run [`verify_new_asset`] on the
/// result before it is sent.
pub fn build_new_asset_with(
    inputs: &[SpendInput],
    change: &TxOut,
    req: &NewAssetRequest,
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<SignedTx, IssueError> {
    check_request(req)?;
    check_rtm_scripts(inputs.iter().map(|i| i.prev_script.as_slice()))?;
    check_change(change)?;
    let outputs = std::slice::from_ref(change);
    check_special_fee(inputs.iter().map(|i| i.value), outputs, req.fee)?;
    let owner = resolve_owner(req.owner, keychain, imported)?;
    let payload = new_asset_payload(req, owner.key_id, &unsigned_vins(inputs));
    Ok(build_impl(
        inputs,
        outputs,
        keychain,
        imported,
        FUTURE_VERSION,
        TxType::NewAsset.to_u8() as u16,
        payload.to_payload(),
    )?)
}

/// The pre-broadcast self-check of a create (spec §3.2 step 4; must-never
/// §6 item 1, a stranded asset). Re-verifies every input signature
/// ([`verify_signed`]) against `prevouts`, re-decodes the tx and its payload
/// from the signed bytes, and requires:
///
/// - RTM-only prevouts, `nVersion 3`, `nType 8`, `inputsHash` over the
///   inputs;
/// - `ownerAddress` = hash160 of `req.owner`'s public key, and a throwaway
///   compact signature by that key (`sign_compact`) recovers to it, which
///   proves the wallet holds the private key;
/// - `targetAddress` = `req.target` (whatever it is, in or outside the
///   wallet);
/// - `fee` = `req.fee`, the gated value (1-255);
/// - `isRoot` 1, `type` 0, `isUnique` 0, collateral zero, `issueFrequency`
///   0, empty external-chain fields;
/// - a valid root name, `referenceHash` ≤ 128 bytes, decimals ≤ 8, at least
///   one mint, a whole amount, and every form field equal to `req`'s;
/// - exactly one output, plain P2PKH RTM change at or above dust, and
///   `Σ prevouts − Σ outputs ≥ fee × COIN`.
pub fn verify_new_asset(
    tx: &RawTx,
    prevouts: &[PrevOut],
    req: &NewAssetRequest,
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
    sign_compact: CompactSigner<'_>,
) -> Result<(), IssueError> {
    check_rtm_scripts(prevouts.iter().map(|p| p.script.as_slice()))?;
    verify_signed(tx, prevouts)?;
    let tx = redecode(tx)?;
    check_shape(&tx, TxType::NewAsset)?;
    let p = NewAssetTx::from_payload(&tx.extra_payload)
        .map_err(|e| IssueError::Payload(e.to_string()))?;
    if p.inputs_hash != inputs_hash(&tx.inputs) {
        return Err(IssueError::InputsHashMismatch);
    }

    // The owner is the stored key source's own key, and the wallet can sign
    // with it: a test signature must recover to the payload's owner.
    let owner = resolve_owner(req.owner, keychain, imported)?;
    if p.owner_address != owner.key_id {
        return Err(IssueError::OwnerMismatch);
    }
    let digest = signed_message_digest(OWNER_CHECK_MESSAGE.as_bytes());
    let sig =
        sign_compact(&digest, &owner.secret, owner.compressed()).map_err(IssueError::Signer)?;
    if recovered_key_id(&digest, &sig) != Some(p.owner_address) {
        return Err(IssueError::OwnerKeyCheck);
    }

    if p.target_address != req.target {
        return Err(IssueError::TargetMismatch);
    }
    check_fee(req.fee)?;
    if p.fee != req.fee {
        return Err(IssueError::FeeMismatch {
            payload: p.fee,
            gated: req.fee,
        });
    }

    check_plain_root(&p)?;
    if p.collateral_address != Hash160::ZERO {
        return Err(IssueError::NotPlainRoot("collateralAddress"));
    }
    if p.issue_frequency != 0 {
        return Err(IssueError::NotPlainRoot("issueFrequency"));
    }
    if p.ex_chain_type != 0
        || !p.external_payout_script.is_empty()
        || p.external_txid != Txid::ZERO
        || p.external_confirmations != 0
    {
        return Err(IssueError::NotPlainRoot("external chain fields"));
    }

    check_asset_fields(
        &p.name,
        &p.reference_hash,
        p.decimal_point,
        p.max_mint_count,
        p.amount,
    )?;
    check_request(req)?;
    for (field, same) in [
        ("name", p.name == req.name),
        ("updatable", p.updatable == req.updatable),
        ("maxMintCount", p.max_mint_count == req.max_mint_count),
        ("decimalPoint", p.decimal_point == req.decimal_point),
        ("referenceHash", p.reference_hash == req.reference_hash),
        ("amount", p.amount == req.amount),
    ] {
        if !same {
            return Err(IssueError::FieldMismatch(field));
        }
    }

    match tx.outputs.as_slice() {
        [change] => check_change(change)?,
        other => {
            return Err(IssueError::OutputCount {
                got: other.len(),
                want: 1,
            });
        }
    }
    check_special_fee(prevouts.iter().map(|p| p.value), &tx.outputs, req.fee)
}

/// Assemble and sign a type-10 mint (spec §3.3 step 4): `nVersion 3`,
/// `nType 10`, outputs `[asset output, change]` ([`mint_output`] pays the
/// creating tx's target exactly its `amount`), and the payload (`assetId` =
/// the creating txid, `fee`, `inputsHash`) whose `vchSig` is
/// `sign_compact` by the owner key over the signed-message digest of
/// [`mint_sign_string`] with `req.circulating_supply`.
///
/// Refuses before anything is signed: a fee outside 1-255, a creating tx
/// that is not a plain root type-0 create, an asset coin input, a bad
/// change output, an uncovered special fee, or an owner key whose key id is
/// not the asset's `ownerAddress`. `params` names the chain whose base58
/// addresses go into the sign string. Run [`verify_mint`] on the result
/// before it is sent.
pub fn build_mint_with(
    inputs: &[SpendInput],
    change: &TxOut,
    req: &MintRequest<'_>,
    params: &Params,
    sign_compact: CompactSigner<'_>,
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<SignedTx, IssueError> {
    check_fee(req.fee)?;
    let (asset, asset_id) = read_creating_tx(req.creating_tx)?;
    check_rtm_scripts(inputs.iter().map(|i| i.prev_script.as_slice()))?;
    check_change(change)?;
    let outputs = [mint_output(&asset, &asset_id)?, change.clone()];
    check_special_fee(inputs.iter().map(|i| i.value), &outputs, req.fee)?;
    let owner = resolve_owner(req.owner, keychain, imported)?;
    if owner.key_id != asset.owner_address {
        return Err(IssueError::NotAssetOwner);
    }

    let mut mint = MintAssetTx {
        version: ASSET_PAYLOAD_VERSION,
        asset_id,
        fee: req.fee,
        inputs_hash: inputs_hash(&unsigned_vins(inputs)),
        sig: Vec::new(),
    };
    let message = mint_sign_string(
        &asset.name,
        &asset.owner_address,
        &asset.target_address,
        req.circulating_supply,
        &mint,
        params,
    );
    let sig = sign_compact(
        &signed_message_digest(message.as_bytes()),
        &owner.secret,
        owner.compressed(),
    )
    .map_err(IssueError::Signer)?;
    mint.sig = sig.to_vec();

    Ok(build_impl(
        inputs,
        &outputs,
        keychain,
        imported,
        FUTURE_VERSION,
        TxType::MintAsset.to_u8() as u16,
        mint.to_payload(),
    )?)
}

/// The pre-broadcast self-check of a mint (spec §3.3 step 5; must-never §6
/// item 4, a mint by a non-owner). Re-verifies every input signature
/// against `prevouts`, re-decodes the tx and its payload from the signed
/// bytes, and requires:
///
/// - RTM-only prevouts, `nVersion 3`, `nType 10`, `inputsHash` over the
///   inputs, `fee` = `gated_fee` (1-255);
/// - `assetId` = the id of `creating_tx` (a plain root type-0 create);
/// - exactly one asset output: 0 RTM, paying the creating tx's
///   `targetAddress`, a non-unique transfer of exactly its `amount`; and
///   exactly one RTM output, the plain P2PKH change at or above dust;
/// - `recover_compact` of `vchSig` over the sign string (with
///   `circulating_supply`, whole units before this mint) gives the creating
///   tx's `ownerAddress`;
/// - `Σ prevouts − Σ outputs ≥ fee × COIN`.
pub fn verify_mint(
    tx: &RawTx,
    prevouts: &[PrevOut],
    creating_tx: &RawTx,
    circulating_supply: u64,
    gated_fee: u16,
    params: &Params,
) -> Result<(), IssueError> {
    check_rtm_scripts(prevouts.iter().map(|p| p.script.as_slice()))?;
    verify_signed(tx, prevouts)?;
    let tx = redecode(tx)?;
    check_mint_tx(&tx, creating_tx, circulating_supply, gated_fee, params)?;
    check_special_fee(prevouts.iter().map(|p| p.value), &tx.outputs, gated_fee)
}

/// The payload, output and signature part of [`verify_mint`] (no prevouts
/// needed, so Core's own mints can be run through it).
fn check_mint_tx(
    tx: &RawTx,
    creating_tx: &RawTx,
    circulating_supply: u64,
    gated_fee: u16,
    params: &Params,
) -> Result<(), IssueError> {
    check_shape(tx, TxType::MintAsset)?;
    let m = MintAssetTx::from_payload(&tx.extra_payload)
        .map_err(|e| IssueError::Payload(e.to_string()))?;
    if m.inputs_hash != inputs_hash(&tx.inputs) {
        return Err(IssueError::InputsHashMismatch);
    }
    check_fee(gated_fee)?;
    if m.fee != gated_fee {
        return Err(IssueError::FeeMismatch {
            payload: m.fee,
            gated: gated_fee,
        });
    }
    let (asset, asset_id) = read_creating_tx(creating_tx)?;
    if m.asset_id != asset_id {
        return Err(IssueError::AssetIdMismatch);
    }

    let (asset_outs, rtm_outs): (Vec<&TxOut>, Vec<&TxOut>) = tx
        .outputs
        .iter()
        .partition(|o| Script::new(o.script.clone()).is_asset_script());
    let [asset_out] = asset_outs.as_slice() else {
        return Err(IssueError::MintOutput("not exactly one asset output"));
    };
    let [change] = rtm_outs.as_slice() else {
        return Err(IssueError::BadChange);
    };
    check_change(change)?;
    check_mint_output(asset_out, &asset, &asset_id)?;

    if !mint_signed_by_owner(&asset, circulating_supply, &m, params) {
        return Err(IssueError::MintSignature);
    }
    Ok(())
}

/// Whether a mint's `vchSig` recovers to the asset's `ownerAddress` over
/// the sign string of spec 1.3 at `circulating_supply` (whole units before
/// this mint) — Core's own owner check (providertx.cpp, `CheckMintAssetTx`)
/// and the last step of [`verify_mint`]. Only the owner key can pass it, so
/// P6-AS6 (A5 review C1) also uses it to decide whether an unconfirmed mint
/// some peer sent counts as a pending mint of the asset.
pub fn mint_signed_by_owner(
    asset: &NewAssetTx,
    circulating_supply: u64,
    mint: &MintAssetTx,
    params: &Params,
) -> bool {
    let message = mint_sign_string(
        &asset.name,
        &asset.owner_address,
        &asset.target_address,
        circulating_supply,
        mint,
        params,
    );
    recovered_key_id(&signed_message_digest(message.as_bytes()), &mint.sig)
        == Some(asset.owner_address)
}

/// The mint's one asset output: 0 RTM, the creating tx's target, the asset
/// id, not unique, exactly `amount`, and byte for byte the script
/// [`mint_output`] builds.
fn check_mint_output(out: &TxOut, asset: &NewAssetTx, asset_id: &str) -> Result<(), IssueError> {
    if out.value != 0 {
        return Err(IssueError::MintOutput("asset output carries RTM"));
    }
    let sc = Script::new(out.script.clone());
    if asset_pkh_prefix(&sc, 0).is_err() || sc.as_bytes()[3..23] != *asset.target_address.as_bytes()
    {
        return Err(IssueError::MintOutput("does not pay the asset's target"));
    }
    let t = sc
        .asset_transfer()
        .map_err(|e| IssueError::Payload(e.to_string()))?;
    if t.asset_id != asset_id {
        return Err(IssueError::MintOutput("names another asset"));
    }
    if t.is_unique || t.unique_id.is_some() {
        return Err(IssueError::MintOutput("is a unique transfer"));
    }
    if t.amount != asset.amount {
        return Err(IssueError::MintOutput(
            "amount is not the asset's amount per mint",
        ));
    }
    if out.script != mint_output(asset, asset_id)?.script {
        return Err(IssueError::MintOutput(
            "script is not the standard mint script",
        ));
    }
    Ok(())
}

/// The owner key resolved from its source: secret, public key in the form
/// its key id comes from (33 bytes, or 65 for an uncompressed imported key),
/// and that key id.
struct OwnerKey {
    secret: SecretKey,
    pubkey: Vec<u8>,
    key_id: Hash160,
}

impl OwnerKey {
    fn compressed(&self) -> bool {
        self.pubkey.len() == 33
    }
}

/// Resolve the owner key through the builder's key-source path (an HD leaf
/// is derived, an imported key is looked up by its hash160).
fn resolve_owner(
    owner: KeySource,
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<OwnerKey, IssueError> {
    let key_id = match owner {
        KeySource::KeyPath(kp) => {
            let kc = keychain.ok_or(IssueError::OwnerKeyUnavailable)?;
            let pk = kc
                .pubkey_at(kp.account, kp.internal, kp.index)
                .map_err(BuildError::from)?;
            Hash160::of(&pk.serialize())
        }
        KeySource::Imported(pkh) => pkh,
    };
    let (secret, pubkey) = key_material_for(0, owner, key_id.as_bytes(), keychain, imported)
        .map_err(|e| match e {
            BuildError::KeySourceUnavailable(_) => IssueError::OwnerKeyUnavailable,
            other => IssueError::Build(other),
        })?;
    Ok(OwnerKey {
        secret,
        key_id: Hash160::of(&pubkey),
        pubkey,
    })
}

/// The creating tx's payload and asset id (its txid in display hex), for a
/// plain root type-0 create only (spec §3.3 step 2).
fn read_creating_tx(creating_tx: &RawTx) -> Result<(NewAssetTx, String), IssueError> {
    if creating_tx.tx_type != TxType::NewAsset.to_u8() as u16 {
        return Err(IssueError::NotACreate);
    }
    // A type-8 payload under any version but 3 is not a special tx at all
    // (A3 review L1): Core reads it as a plain tx and never made an asset.
    check_shape(creating_tx, TxType::NewAsset)?;
    let asset = NewAssetTx::from_payload(&creating_tx.extra_payload)
        .map_err(|e| IssueError::Payload(e.to_string()))?;
    check_plain_root(&asset)?;
    if asset.amount <= 0 {
        return Err(IssueError::BadAmount(asset.amount));
    }
    Ok((asset, asset_id_for_txid(&creating_tx.txid())))
}

/// Root, manual (type 0), not unique: the only kind Core lets this wallet
/// mint (providertx.cpp:369-374) and the only kind it creates.
fn check_plain_root(a: &NewAssetTx) -> Result<(), IssueError> {
    if !a.is_root() {
        return Err(IssueError::NotPlainRoot("isRoot"));
    }
    if a.distribution_type != 0 {
        return Err(IssueError::NotPlainRoot("type"));
    }
    if a.is_unique {
        return Err(IssueError::NotPlainRoot("isUnique"));
    }
    Ok(())
}

/// Every check the request's own values must pass (spec §1.4).
fn check_request(req: &NewAssetRequest) -> Result<(), IssueError> {
    check_asset_fields(
        &req.name,
        &req.reference_hash,
        req.decimal_point,
        req.max_mint_count,
        req.amount,
    )?;
    check_fee(req.fee)?;
    if req.target == Hash160::ZERO {
        return Err(IssueError::NullTarget);
    }
    Ok(())
}

/// Core's create checks on the form fields (spec §1.4), with the RPC's
/// limits for the amount and the mint count.
fn check_asset_fields(
    name: &str,
    reference_hash: &str,
    decimal_point: u8,
    max_mint_count: u16,
    amount: i64,
) -> Result<(), IssueError> {
    if !is_valid_root_name(name) {
        return Err(IssueError::BadName);
    }
    if reference_hash.len() > REFERENCE_HASH_MAX_LEN {
        return Err(IssueError::ReferenceTooLong {
            len: reference_hash.len(),
        });
    }
    if decimal_point > MAX_DECIMAL_POINT {
        return Err(IssueError::BadDecimalPoint(decimal_point));
    }
    if max_mint_count == 0 {
        return Err(IssueError::ZeroMintCount);
    }
    if amount % COIN_I64 != 0 || !(1..=MAX_AMOUNT_UNITS).contains(&(amount / COIN_I64)) {
        return Err(IssueError::BadAmount(amount));
    }
    Ok(())
}

/// 1-255: never 0 (an inactive spork; unknown is not zero) and never more
/// than spork 22's fee byte can say.
fn check_fee(fee: u16) -> Result<(), IssueError> {
    if fee == 0 || fee > u16::from(u8::MAX) {
        return Err(IssueError::BadFee(fee));
    }
    Ok(())
}

/// No asset coin among the spent scripts (spec §3.1, §6 item 5).
fn check_rtm_scripts<'a>(scripts: impl Iterator<Item = &'a [u8]>) -> Result<(), IssueError> {
    for (index, script) in scripts.enumerate() {
        if Script::new(script.to_vec()).is_asset_script() {
            return Err(IssueError::AssetCoinInput(index));
        }
    }
    Ok(())
}

/// The RTM change: a plain 25-byte P2PKH output at or above dust.
fn check_change(out: &TxOut) -> Result<(), IssueError> {
    if Script::new(out.script.clone()).is_p2pkh() && out.value >= DUST_P2PKH {
        Ok(())
    } else {
        Err(IssueError::BadChange)
    }
}

/// `Σ inputs − Σ outputs ≥ fee × COIN` (Core `checkSpecialTxFee` leaves the
/// rest as the miner fee, which must not go negative).
fn check_special_fee(
    input_values: impl Iterator<Item = u64>,
    outputs: &[TxOut],
    fee: u16,
) -> Result<(), IssueError> {
    let inputs: u128 = input_values.map(u128::from).sum();
    let outputs: u128 = outputs.iter().map(|o| u128::from(o.value)).sum();
    let special = u64::from(fee) * COIN;
    if inputs < outputs + u128::from(special) {
        return Err(IssueError::SpecialFeeNotCovered {
            inputs,
            outputs,
            special,
        });
    }
    Ok(())
}

fn check_shape(tx: &RawTx, want: TxType) -> Result<(), IssueError> {
    let want = want.to_u8() as u16;
    if tx.version != FUTURE_VERSION || tx.tx_type != want {
        return Err(IssueError::WrongTxShape {
            version: tx.version,
            tx_type: tx.tx_type,
            want,
        });
    }
    Ok(())
}

/// Serialize and decode again: the self-checks read the signed bytes.
fn redecode(tx: &RawTx) -> Result<RawTx, IssueError> {
    let mut e = Encoder::new();
    tx.encode(&mut e).map_err(|_| BuildError::ReDecode)?;
    let raw = e.finish();
    let mut d = Decoder::new(&raw);
    let decoded = RawTx::decode(&mut d).map_err(|_| BuildError::ReDecode)?;
    if !d.is_finished() {
        return Err(BuildError::ReDecode.into());
    }
    Ok(decoded)
}

fn unsigned_vins(inputs: &[SpendInput]) -> Vec<TxIn> {
    inputs
        .iter()
        .map(|i| TxIn {
            prev_out: i.outpoint,
            script_sig: Vec::new(),
            sequence: FINAL_SEQUENCE,
        })
        .collect()
}

/// The key id a compact signature recovers to over `digest`, hashed in the
/// form its header names (Core `CPubKey::RecoverCompact`: bit 2 of
/// `header − 27` marks a compressed key).
fn recovered_key_id(digest: &[u8; 32], sig: &[u8]) -> Option<Hash160> {
    let pk = recover_compact(digest, sig).ok()?;
    let compressed = (i32::from(*sig.first()?) - 27) & 4 != 0;
    Some(if compressed {
        Hash160::of(&pk.serialize())
    } else {
        Hash160::of(&pk.serialize_uncompressed())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::KeyPath;
    use rl_primitives::asset_tx::SubAssetLink;
    use rl_primitives::hash::Hash256;
    use rl_primitives::tx::OutPoint;
    use secp256k1::{Message, Secp256k1};

    /// A payload mutation and the self-check error it must cause.
    type PayloadCase = (fn(&mut NewAssetTx), IssueError);

    /// A request mutation and the builder error it must cause.
    type RequestCase = (fn(&mut NewAssetRequest), IssueError);

    fn kc() -> Keychain {
        Keychain::from_seed(&[0x2A; 32], &Params::REGTEST).expect("fixed seed")
    }

    fn leaf(index: u32) -> KeySource {
        KeySource::KeyPath(KeyPath {
            account: 0,
            internal: false,
            index,
        })
    }

    fn key_id(kc: &Keychain, internal: bool, index: u32) -> Hash160 {
        Hash160::of(&kc.pubkey_at(0, internal, index).expect("leaf").serialize())
    }

    fn p2pkh(h: &Hash160) -> Vec<u8> {
        let mut s = vec![0x76, 0xA9, 0x14];
        s.extend_from_slice(h.as_bytes());
        s.extend_from_slice(&[0x88, 0xAC]);
        s
    }

    /// Two RTM coins (60 + 46 RTM) on external leaves 3 and 4; `n` makes
    /// the outpoints distinct per tx.
    fn inputs(kc: &Keychain, n: u8) -> Vec<SpendInput> {
        [(3u32, 60 * COIN), (4, 46 * COIN)]
            .iter()
            .enumerate()
            .map(|(i, &(index, value))| SpendInput {
                outpoint: OutPoint {
                    txid: Hash256::of(&[n, i as u8]),
                    vout: i as u32,
                },
                value,
                prev_script: p2pkh(&key_id(kc, false, index)),
                key_source: leaf(index),
            })
            .collect()
    }

    /// 5 RTM change on the change chain: 106 in − 5 out = 100 RTM special
    /// fee + 1 RTM miner fee.
    fn change(kc: &Keychain) -> TxOut {
        TxOut {
            value: 5 * COIN,
            script: p2pkh(&key_id(kc, true, 0)),
        }
    }

    fn prevouts(inputs: &[SpendInput]) -> Vec<PrevOut> {
        inputs
            .iter()
            .map(|i| PrevOut {
                value: i.value,
                script: i.prev_script.clone(),
            })
            .collect()
    }

    fn request(kc: &Keychain) -> NewAssetRequest {
        NewAssetRequest {
            name: "RLAS3.TEST".to_string(),
            updatable: false,
            max_mint_count: 3,
            decimal_point: 2,
            reference_hash: "ipfs-ref".to_string(),
            amount: 100 * COIN_I64,
            fee: 100,
            owner: leaf(0),
            target: key_id(kc, false, 0),
        }
    }

    /// Test-only compact signer in Core's `CKey::SignCompact` layout (the
    /// product signer is card A2's).
    fn sign(
        digest: &[u8; 32],
        secret: &SecretKey,
        compressed: bool,
    ) -> Result<[u8; 65], EcdsaError> {
        let rs = Secp256k1::signing_only()
            .sign_ecdsa_recoverable(&Message::from_digest(*digest), secret);
        let (recid, rs_bytes) = rs.serialize_compact();
        let mut out = [0u8; 65];
        out[0] = 27 + recid.to_i32() as u8 + if compressed { 4 } else { 0 };
        out[1..].copy_from_slice(&rs_bytes);
        Ok(out)
    }

    /// Signs with a key that is not the one it is given.
    fn sign_other(
        digest: &[u8; 32],
        _: &SecretKey,
        compressed: bool,
    ) -> Result<[u8; 65], EcdsaError> {
        let other = SecretKey::from_slice(&[0x77; 32]).expect("valid scalar");
        sign(digest, &other, compressed)
    }

    fn build_create(kc: &Keychain, req: &NewAssetRequest) -> RawTx {
        build_new_asset_with(&inputs(kc, 1), &change(kc), req, Some(kc), None)
            .expect("create builds")
            .tx
    }

    fn verify_create(kc: &Keychain, tx: &RawTx, req: &NewAssetRequest) -> Result<(), IssueError> {
        verify_new_asset(tx, &prevouts(&inputs(kc, 1)), req, Some(kc), None, &sign)
    }

    /// A tx with a hand-made payload and outputs, with valid input
    /// signatures, so only the self-checks can catch what is wrong.
    fn craft(kc: &Keychain, n: u8, outputs: &[TxOut], tx_type: TxType, payload: Vec<u8>) -> RawTx {
        build_impl(
            &inputs(kc, n),
            outputs,
            Some(kc),
            None,
            FUTURE_VERSION,
            tx_type.to_u8() as u16,
            payload,
        )
        .expect("crafted tx signs")
        .tx
    }

    fn round_trip(tx: &RawTx) {
        let mut e = Encoder::new();
        tx.encode(&mut e).expect("encodes");
        let raw = e.finish();
        let mut d = Decoder::new(&raw);
        assert_eq!(&RawTx::decode(&mut d).expect("decodes"), tx);
        assert!(d.is_finished());
    }

    #[test]
    fn create_builds_round_trips_and_passes_its_self_check() {
        let kc = kc();
        let req = request(&kc);
        let tx = build_create(&kc, &req);
        assert_eq!((tx.version, tx.tx_type), (3, 8));
        round_trip(&tx);
        // The A1 decoder reads the payload back; it re-encodes byte for byte.
        let p = NewAssetTx::from_payload(&tx.extra_payload).expect("payload decodes");
        assert_eq!(p.to_payload(), tx.extra_payload);
        assert_eq!(
            p,
            new_asset_payload(&req, key_id(&kc, false, 0), &tx.inputs)
        );
        assert_eq!(p.inputs_hash, inputs_hash(&tx.inputs));
        assert!(p.is_root() && !p.is_unique && p.distribution_type == 0);
        assert_eq!(p.collateral_address, Hash160::ZERO);
        assert_eq!(p.owner_address, key_id(&kc, false, 0));
        assert_eq!(p.target_address, key_id(&kc, false, 0));
        assert_eq!(tx.outputs, vec![change(&kc)]);
        verify_signed(&tx, &prevouts(&inputs(&kc, 1))).expect("inputs verify");
        assert_eq!(verify_create(&kc, &tx, &req), Ok(()));
    }

    /// The owner, 11-28 (Q3): owner and target differ, the target outside the
    /// wallet.
    #[test]
    fn create_with_the_owner_apart_from_a_target_outside_the_wallet() {
        let kc = kc();
        let outside = Hash160::from_stored([0x5E; 20]);
        let mut req = request(&kc);
        req.owner = leaf(1);
        req.target = outside;
        let tx = build_create(&kc, &req);
        let p = NewAssetTx::from_payload(&tx.extra_payload).expect("payload decodes");
        assert_eq!(p.owner_address, key_id(&kc, false, 1));
        assert_eq!(p.target_address, outside);
        assert_ne!(p.owner_address, p.target_address);
        assert_eq!(verify_create(&kc, &tx, &req), Ok(()));
    }

    /// Q5: an imported owner key, compressed and uncompressed, creates and
    /// mints; without its account (or watch-only) the owner is refused.
    #[test]
    fn an_imported_owner_key_creates_and_mints_in_both_forms() {
        let kc = kc();
        for compressed in [true, false] {
            let mut imported = ImportedAccount::new();
            let owner_id = Hash160::of(
                &imported
                    .ingest(&[0x11; 32], compressed)
                    .expect("ingest")
                    .public_key_bytes(),
            );
            let mut req = request(&kc);
            req.owner = KeySource::Imported(owner_id);
            let ins = inputs(&kc, 1);
            let tx = build_new_asset_with(&ins, &change(&kc), &req, Some(&kc), Some(&imported))
                .expect("create builds")
                .tx;
            let p = NewAssetTx::from_payload(&tx.extra_payload).expect("payload decodes");
            assert_eq!(p.owner_address, owner_id);
            assert_eq!(
                verify_new_asset(
                    &tx,
                    &prevouts(&ins),
                    &req,
                    Some(&kc),
                    Some(&imported),
                    &sign
                ),
                Ok(())
            );
            assert_eq!(
                build_new_asset_with(&ins, &change(&kc), &req, Some(&kc), None),
                Err(IssueError::OwnerKeyUnavailable)
            );

            let mint_req = MintRequest {
                creating_tx: &tx,
                circulating_supply: 0,
                fee: 100,
                owner: req.owner,
            };
            let mins = inputs(&kc, 7);
            let mint = build_mint_with(
                &mins,
                &change(&kc),
                &mint_req,
                &Params::REGTEST,
                &sign,
                Some(&kc),
                Some(&imported),
            )
            .expect("mint builds")
            .tx;
            assert_eq!(
                verify_mint(&mint, &prevouts(&mins), &tx, 0, 100, &Params::REGTEST),
                Ok(()),
                "compressed {compressed}"
            );
        }
        let req = request(&kc);
        assert_eq!(
            build_new_asset_with(&inputs(&kc, 1), &change(&kc), &req, None, None),
            Err(IssueError::OwnerKeyUnavailable)
        );
    }

    #[test]
    fn create_self_check_refuses_a_wrong_owner_target_fee_or_field() {
        let kc = kc();
        let req = request(&kc);
        let tx = build_create(&kc, &req);
        let with = |f: fn(&mut NewAssetRequest)| {
            let mut r = req.clone();
            f(&mut r);
            verify_create(&kc, &tx, &r)
        };
        assert_eq!(with(|r| r.owner = leaf(1)), Err(IssueError::OwnerMismatch));
        assert_eq!(
            with(|r| r.target = Hash160::from_stored([0x5E; 20])),
            Err(IssueError::TargetMismatch)
        );
        assert_eq!(
            with(|r| r.fee = 101),
            Err(IssueError::FeeMismatch {
                payload: 100,
                gated: 101
            })
        );
        assert_eq!(with(|r| r.fee = 0), Err(IssueError::BadFee(0)));
        assert_eq!(
            with(|r| r.name = "RLAS3.OTHER".to_string()),
            Err(IssueError::FieldMismatch("name"))
        );
        assert_eq!(
            with(|r| r.amount = 200 * COIN_I64),
            Err(IssueError::FieldMismatch("amount"))
        );
        assert_eq!(
            with(|r| r.updatable = true),
            Err(IssueError::FieldMismatch("updatable"))
        );
    }

    #[test]
    fn create_self_check_refuses_an_owner_key_that_does_not_sign_for_the_owner() {
        let kc = kc();
        let req = request(&kc);
        let tx = build_create(&kc, &req);
        let pv = prevouts(&inputs(&kc, 1));
        assert_eq!(
            verify_new_asset(&tx, &pv, &req, Some(&kc), None, &sign_other),
            Err(IssueError::OwnerKeyCheck)
        );
        let failing = |_: &[u8; 32], _: &SecretKey, _: bool| -> Result<[u8; 65], EcdsaError> {
            Err(EcdsaError::MalformedCompact)
        };
        assert_eq!(
            verify_new_asset(&tx, &pv, &req, Some(&kc), None, &failing),
            Err(IssueError::Signer(EcdsaError::MalformedCompact))
        );
        let garbage = |_: &[u8; 32], _: &SecretKey, _: bool| -> Result<[u8; 65], EcdsaError> {
            Ok([0u8; 65])
        };
        assert_eq!(
            verify_new_asset(&tx, &pv, &req, Some(&kc), None, &garbage),
            Err(IssueError::OwnerKeyCheck)
        );
    }

    #[test]
    fn create_self_check_refuses_a_wrong_tx_type_or_a_payload_that_is_not_a_plain_root() {
        let kc = kc();
        let req = request(&kc);
        let base = new_asset_payload(&req, key_id(&kc, false, 0), &unsigned_vins(&inputs(&kc, 1)));
        let out = [change(&kc)];
        let check = |tx_type: TxType, p: &NewAssetTx| {
            verify_create(&kc, &craft(&kc, 1, &out, tx_type, p.to_payload()), &req)
        };
        // The crafting harness itself produces a passing tx.
        assert_eq!(check(TxType::NewAsset, &base), Ok(()));
        assert_eq!(
            check(TxType::Future, &base),
            Err(IssueError::WrongTxShape {
                version: 3,
                tx_type: 7,
                want: 8
            })
        );
        assert_eq!(
            check(TxType::MintAsset, &base),
            Err(IssueError::WrongTxShape {
                version: 3,
                tx_type: 10,
                want: 8
            })
        );
        let cases: Vec<PayloadCase> = vec![
            (
                |p| p.distribution_type = 1,
                IssueError::NotPlainRoot("type"),
            ),
            (|p| p.is_unique = true, IssueError::NotPlainRoot("isUnique")),
            (
                |p| {
                    p.sub_asset = Some(SubAssetLink {
                        root_id: "ROOT".to_string(),
                        sig: vec![0; 65],
                    })
                },
                IssueError::NotPlainRoot("isRoot"),
            ),
            (
                |p| p.collateral_address = Hash160::from_stored([1; 20]),
                IssueError::NotPlainRoot("collateralAddress"),
            ),
            (
                |p| p.issue_frequency = 1,
                IssueError::NotPlainRoot("issueFrequency"),
            ),
            (
                |p| p.ex_chain_type = 1,
                IssueError::NotPlainRoot("external chain fields"),
            ),
            (
                |p| p.external_payout_script = vec![0x51],
                IssueError::NotPlainRoot("external chain fields"),
            ),
            (
                |p| p.external_txid = Txid::from_stored([7; 32]),
                IssueError::NotPlainRoot("external chain fields"),
            ),
            (
                |p| p.external_confirmations = 1,
                IssueError::NotPlainRoot("external chain fields"),
            ),
            (
                |p| p.inputs_hash = Hash256::ZERO,
                IssueError::InputsHashMismatch,
            ),
            (|p| p.name = "lower".to_string(), IssueError::BadName),
            (
                |p| p.reference_hash = "R".repeat(129),
                IssueError::ReferenceTooLong { len: 129 },
            ),
            (|p| p.decimal_point = 9, IssueError::BadDecimalPoint(9)),
            (|p| p.max_mint_count = 0, IssueError::ZeroMintCount),
            (
                |p| p.amount = COIN_I64 / 2,
                IssueError::BadAmount(COIN_I64 / 2),
            ),
        ];
        for (mutate, want) in cases {
            let mut p = base.clone();
            mutate(&mut p);
            assert_eq!(check(TxType::NewAsset, &p), Err(want));
        }
    }

    #[test]
    fn create_refuses_a_missing_or_bad_change_output() {
        let kc = kc();
        let req = request(&kc);
        let ins = inputs(&kc, 1);
        let mut dust = change(&kc);
        dust.value = DUST_P2PKH - 1;
        let mut op_return = change(&kc);
        op_return.script = vec![0x6A, 0x01, 0x00];
        for bad in [&dust, &op_return] {
            assert_eq!(
                build_new_asset_with(&ins, bad, &req, Some(&kc), None),
                Err(IssueError::BadChange)
            );
        }
        let payload =
            new_asset_payload(&req, key_id(&kc, false, 0), &unsigned_vins(&ins)).to_payload();
        let no_change = craft(&kc, 1, &[op_return], TxType::NewAsset, payload.clone());
        assert_eq!(
            verify_create(&kc, &no_change, &req),
            Err(IssueError::BadChange)
        );
        let mut small = change(&kc);
        small.value = COIN / 2;
        let two = craft(&kc, 1, &[small.clone(), small], TxType::NewAsset, payload);
        assert_eq!(
            verify_create(&kc, &two, &req),
            Err(IssueError::OutputCount { got: 2, want: 1 })
        );
    }

    fn asset_script(to: Hash160, asset_id: &str, amount: i64) -> Vec<u8> {
        let t = AssetTransfer {
            asset_id: asset_id.to_string(),
            is_unique: false,
            unique_id: None,
            amount,
        };
        Script::p2pkh_asset_transfer(to, &t)
            .expect("asset script")
            .as_bytes()
            .to_vec()
    }

    #[test]
    fn asset_coins_are_refused_as_inputs() {
        let kc = kc();
        let req = request(&kc);
        let mut ins = inputs(&kc, 1);
        ins[1].prev_script = asset_script(key_id(&kc, false, 4), &"ab".repeat(32), COIN_I64);
        assert_eq!(
            build_new_asset_with(&ins, &change(&kc), &req, Some(&kc), None),
            Err(IssueError::AssetCoinInput(1))
        );
        let tx = build_create(&kc, &req);
        let mut pv = prevouts(&inputs(&kc, 1));
        pv[1].script = ins[1].prev_script.clone();
        assert_eq!(
            verify_new_asset(&tx, &pv, &req, Some(&kc), None, &sign),
            Err(IssueError::AssetCoinInput(1))
        );

        let mint_req = MintRequest {
            creating_tx: &tx,
            circulating_supply: 0,
            fee: 100,
            owner: leaf(0),
        };
        let r = build_mint_with(
            &ins,
            &change(&kc),
            &mint_req,
            &Params::REGTEST,
            &sign,
            Some(&kc),
            None,
        );
        assert_eq!(r, Err(IssueError::AssetCoinInput(1)));
        let mint = build_mint(&kc, &mint_req, &sign).expect("mint builds");
        let mut pv = prevouts(&inputs(&kc, 7));
        pv[1].script = ins[1].prev_script.clone();
        assert_eq!(
            verify_mint(&mint, &pv, &tx, 0, 100, &Params::REGTEST),
            Err(IssueError::AssetCoinInput(1))
        );
    }

    #[test]
    fn the_special_fee_must_sit_inside_inputs_minus_outputs() {
        let kc = kc();
        let req = request(&kc);
        let mut big_change = change(&kc);
        big_change.value = 7 * COIN; // 106 − 7 = 99 RTM < 100
        assert_eq!(
            build_new_asset_with(&inputs(&kc, 1), &big_change, &req, Some(&kc), None),
            Err(IssueError::SpecialFeeNotCovered {
                inputs: u128::from(106 * COIN),
                outputs: u128::from(7 * COIN),
                special: 100 * COIN,
            })
        );
        // The prevout values are not in the legacy sighash, so only the fee
        // check sees inputs that are worth less.
        let tx = build_create(&kc, &req);
        let mut pv = prevouts(&inputs(&kc, 1));
        pv[0].value -= 2 * COIN;
        assert!(matches!(
            verify_new_asset(&tx, &pv, &req, Some(&kc), None, &sign),
            Err(IssueError::SpecialFeeNotCovered { .. })
        ));
        let creating = build_create(&kc, &req);
        let mint = build_mint(&kc, &mint_req(&creating), &sign).expect("mint builds");
        let mut pv = prevouts(&inputs(&kc, 7));
        pv[1].value -= 2 * COIN;
        assert!(matches!(
            verify_mint(&mint, &pv, &creating, 0, 100, &Params::REGTEST),
            Err(IssueError::SpecialFeeNotCovered { .. })
        ));
    }

    #[test]
    fn the_builder_refuses_form_values_core_would_reject() {
        let kc = kc();
        let cases: Vec<RequestCase> = vec![
            (|r| r.name = "RTM".to_string(), IssueError::BadName),
            (|r| r.name = "AB".to_string(), IssueError::BadName),
            (
                |r| r.reference_hash = "R".repeat(129),
                IssueError::ReferenceTooLong { len: 129 },
            ),
            (|r| r.decimal_point = 9, IssueError::BadDecimalPoint(9)),
            (|r| r.max_mint_count = 0, IssueError::ZeroMintCount),
            (|r| r.amount = 0, IssueError::BadAmount(0)),
            (|r| r.amount = -COIN_I64, IssueError::BadAmount(-COIN_I64)),
            (
                |r| r.amount = COIN_I64 + 1,
                IssueError::BadAmount(COIN_I64 + 1),
            ),
            (
                |r| r.amount = (MAX_AMOUNT_UNITS + 1) * COIN_I64,
                IssueError::BadAmount((MAX_AMOUNT_UNITS + 1) * COIN_I64),
            ),
            (|r| r.fee = 0, IssueError::BadFee(0)),
            (|r| r.fee = 256, IssueError::BadFee(256)),
            (|r| r.target = Hash160::ZERO, IssueError::NullTarget),
        ];
        for (mutate, want) in cases {
            let mut req = request(&kc);
            mutate(&mut req);
            assert_eq!(
                build_new_asset_with(&inputs(&kc, 1), &change(&kc), &req, Some(&kc), None),
                Err(want)
            );
        }
        let mut req = request(&kc);
        req.reference_hash = "R".repeat(128);
        req.amount = MAX_AMOUNT_UNITS * COIN_I64;
        req.decimal_point = 8;
        req.max_mint_count = u16::MAX;
        let tx = build_create(&kc, &req);
        assert_eq!(verify_create(&kc, &tx, &req), Ok(()));
    }

    fn mint_req(creating: &RawTx) -> MintRequest<'_> {
        MintRequest {
            creating_tx: creating,
            circulating_supply: 0,
            fee: 100,
            owner: leaf(0),
        }
    }

    fn build_mint(
        kc: &Keychain,
        req: &MintRequest<'_>,
        signer: CompactSigner<'_>,
    ) -> Result<RawTx, IssueError> {
        build_mint_with(
            &inputs(kc, 7),
            &change(kc),
            req,
            &Params::REGTEST,
            signer,
            Some(kc),
            None,
        )
        .map(|s| s.tx)
    }

    fn check_mint(
        kc: &Keychain,
        tx: &RawTx,
        creating: &RawTx,
        supply: u64,
        fee: u16,
    ) -> Result<(), IssueError> {
        verify_mint(
            tx,
            &prevouts(&inputs(kc, 7)),
            creating,
            supply,
            fee,
            &Params::REGTEST,
        )
    }

    #[test]
    fn mint_builds_round_trips_and_passes_its_self_check() {
        let kc = kc();
        let creating = build_create(&kc, &request(&kc));
        let mut req = mint_req(&creating);
        req.circulating_supply = 200;
        let tx = build_mint(&kc, &req, &sign).expect("mint builds");
        assert_eq!((tx.version, tx.tx_type), (3, 10));
        round_trip(&tx);
        let m = MintAssetTx::from_payload(&tx.extra_payload).expect("payload decodes");
        assert_eq!(m.to_payload(), tx.extra_payload);
        assert_eq!(m.asset_id, creating.txid().to_display_hex());
        assert_eq!(m.asset_txid().expect("hex id"), creating.txid());
        assert_eq!(m.fee, 100);
        assert_eq!(m.inputs_hash, inputs_hash(&tx.inputs));
        assert_eq!(m.sig.len(), 65);
        // One asset output of exactly `amount` to the target, then change.
        assert_eq!(tx.outputs.len(), 2);
        assert_eq!(tx.outputs[0].value, 0);
        assert_eq!(
            tx.outputs[0].script,
            asset_script(key_id(&kc, false, 0), &m.asset_id, 100 * COIN_I64)
        );
        assert_eq!(tx.outputs[1], change(&kc));
        verify_signed(&tx, &prevouts(&inputs(&kc, 7))).expect("inputs verify");
        assert_eq!(check_mint(&kc, &tx, &creating, 200, 100), Ok(()));
    }

    #[test]
    fn mint_pays_a_target_outside_the_wallet() {
        let kc = kc();
        let outside = Hash160::from_stored([0x5E; 20]);
        let mut create = request(&kc);
        create.target = outside;
        let creating = build_create(&kc, &create);
        let tx = build_mint(&kc, &mint_req(&creating), &sign).expect("mint builds");
        assert_eq!(&tx.outputs[0].script[3..23], outside.as_bytes());
        assert_eq!(check_mint(&kc, &tx, &creating, 0, 100), Ok(()));
    }

    #[test]
    fn mint_self_check_refuses_a_wrong_supply_signature_or_fee() {
        let kc = kc();
        let creating = build_create(&kc, &request(&kc));
        let tx = build_mint(&kc, &mint_req(&creating), &sign).expect("mint builds");
        // A wrong supply in the sign string recovers to another key.
        assert_eq!(
            check_mint(&kc, &tx, &creating, 100, 100),
            Err(IssueError::MintSignature)
        );
        assert_eq!(
            check_mint(&kc, &tx, &creating, 0, 101),
            Err(IssueError::FeeMismatch {
                payload: 100,
                gated: 101
            })
        );
        // A signer that signs with another key, or returns junk.
        let other = build_mint(&kc, &mint_req(&creating), &sign_other).expect("mint builds");
        assert_eq!(
            check_mint(&kc, &other, &creating, 0, 100),
            Err(IssueError::MintSignature)
        );
        let garbage = |_: &[u8; 32], _: &SecretKey, _: bool| -> Result<[u8; 65], EcdsaError> {
            Ok([0x1F; 65])
        };
        let junk = build_mint(&kc, &mint_req(&creating), &garbage).expect("mint builds");
        assert_eq!(
            check_mint(&kc, &junk, &creating, 0, 100),
            Err(IssueError::MintSignature)
        );
        let failing = |_: &[u8; 32], _: &SecretKey, _: bool| -> Result<[u8; 65], EcdsaError> {
            Err(EcdsaError::MalformedCompact)
        };
        assert_eq!(
            build_mint(&kc, &mint_req(&creating), &failing),
            Err(IssueError::Signer(EcdsaError::MalformedCompact))
        );
    }

    #[test]
    fn mint_refuses_a_non_owner_another_asset_or_a_tx_that_is_not_a_create() {
        let kc = kc();
        let creating = build_create(&kc, &request(&kc));
        let mut req = mint_req(&creating);
        req.owner = leaf(5);
        assert_eq!(build_mint(&kc, &req, &sign), Err(IssueError::NotAssetOwner));
        let mut req = mint_req(&creating);
        req.fee = 0;
        assert_eq!(build_mint(&kc, &req, &sign), Err(IssueError::BadFee(0)));

        let tx = build_mint(&kc, &mint_req(&creating), &sign).expect("mint builds");
        let mut other_req = request(&kc);
        other_req.name = "RLAS3.OTHER".to_string();
        let other =
            build_new_asset_with(&inputs(&kc, 9), &change(&kc), &other_req, Some(&kc), None)
                .expect("create builds")
                .tx;
        assert_eq!(
            check_mint(&kc, &tx, &other, 0, 100),
            Err(IssueError::AssetIdMismatch)
        );
        // A mint is not a create; neither is a crafted type-8 sub-asset.
        assert_eq!(
            build_mint(&kc, &mint_req(&tx), &sign),
            Err(IssueError::NotACreate)
        );
        let mut managed = new_asset_payload(&request(&kc), key_id(&kc, false, 0), &[]);
        managed.distribution_type = 1;
        let manual_only = craft(
            &kc,
            9,
            &[change(&kc)],
            TxType::NewAsset,
            managed.to_payload(),
        );
        assert_eq!(
            build_mint(&kc, &mint_req(&manual_only), &sign),
            Err(IssueError::NotPlainRoot("type"))
        );
    }

    #[test]
    fn mint_self_check_refuses_a_wrong_asset_output_or_missing_change() {
        let kc = kc();
        let creating = build_create(&kc, &request(&kc));
        let good = build_mint(&kc, &mint_req(&creating), &sign).expect("mint builds");
        let id = creating.txid().to_display_hex();
        let target = key_id(&kc, false, 0);
        let out = |to: Hash160, amount: i64, value: u64| TxOut {
            value,
            script: asset_script(to, &id, amount),
        };
        let amount = 100 * COIN_I64;
        let ch = change(&kc);
        let check = |outs: &[TxOut]| {
            let tx = craft(&kc, 7, outs, TxType::MintAsset, good.extra_payload.clone());
            check_mint(&kc, &tx, &creating, 0, 100)
        };
        // The crafting harness itself produces a passing tx.
        assert_eq!(check(&[out(target, amount, 0), ch.clone()]), Ok(()));
        assert_eq!(
            check(&[out(target, amount - COIN_I64, 0), ch.clone()]),
            Err(IssueError::MintOutput(
                "amount is not the asset's amount per mint"
            ))
        );
        assert_eq!(
            check(&[out(key_id(&kc, false, 1), amount, 0), ch.clone()]),
            Err(IssueError::MintOutput("does not pay the asset's target"))
        );
        assert_eq!(
            check(&[out(target, amount, 1), ch.clone()]),
            Err(IssueError::MintOutput("asset output carries RTM"))
        );
        assert_eq!(
            check(&[
                out(target, amount / 2, 0),
                out(target, amount / 2, 0),
                ch.clone()
            ]),
            Err(IssueError::MintOutput("not exactly one asset output"))
        );
        assert_eq!(
            check(std::slice::from_ref(&ch)),
            Err(IssueError::MintOutput("not exactly one asset output"))
        );
        assert_eq!(check(&[out(target, amount, 0)]), Err(IssueError::BadChange));
        let mut small = ch.clone();
        small.value = DUST_P2PKH - 1;
        assert_eq!(
            check(&[out(target, amount, 0), small]),
            Err(IssueError::BadChange)
        );
        let wrong_id = TxOut {
            value: 0,
            script: asset_script(target, &"cd".repeat(32), amount),
        };
        assert_eq!(
            check(&[wrong_id, ch.clone()]),
            Err(IssueError::MintOutput("names another asset"))
        );
        // A3 review L2: a unique transfer of the right asset, target and
        // amount is still not a mint output.
        let unique = AssetTransfer {
            asset_id: id.clone(),
            is_unique: true,
            unique_id: Some(0),
            amount,
        };
        let unique_out = TxOut {
            value: 0,
            script: Script::p2pkh_asset_transfer(target, &unique)
                .expect("asset script")
                .as_bytes()
                .to_vec(),
        };
        assert_eq!(
            check(&[unique_out, ch]),
            Err(IssueError::MintOutput("is a unique transfer"))
        );
    }

    /// A3 review L1 + L2: the mint self-check refuses a tx of the wrong
    /// shape, a payload whose inputs hash is not the tx's, and a gated fee
    /// outside 1..=255; the builder refuses a creating tx that is not
    /// version 3.
    #[test]
    fn mint_refuses_a_wrong_shape_inputs_hash_gated_fee_or_creating_version() {
        let kc = kc();
        let creating = build_create(&kc, &request(&kc));
        let good = build_mint(&kc, &mint_req(&creating), &sign).expect("mint builds");
        let outs = good.outputs.clone();
        let check = |tx_type: TxType, payload: Vec<u8>| {
            let tx = craft(&kc, 7, &outs, tx_type, payload);
            check_mint(&kc, &tx, &creating, 0, 100)
        };
        assert_eq!(check(TxType::MintAsset, good.extra_payload.clone()), Ok(()));
        assert_eq!(
            check(TxType::Future, good.extra_payload.clone()),
            Err(IssueError::WrongTxShape {
                version: 3,
                tx_type: 7,
                want: 10
            })
        );
        // A version-2 tx: the shape check comes first (its signatures were
        // made for version 3, so the full check stops at them).
        let mut v2 = good.clone();
        v2.version = 2;
        assert!(matches!(
            check_mint_tx(&v2, &creating, 0, 100, &Params::REGTEST),
            Err(IssueError::WrongTxShape { version: 2, .. })
        ));
        assert!(check_mint(&kc, &v2, &creating, 0, 100).is_err());
        let mut m = MintAssetTx::from_payload(&good.extra_payload).expect("payload decodes");
        m.inputs_hash = Hash256::ZERO;
        assert_eq!(
            check(TxType::MintAsset, m.to_payload()),
            Err(IssueError::InputsHashMismatch)
        );
        for gated in [0, 256] {
            assert_eq!(
                check_mint(&kc, &good, &creating, 0, gated),
                Err(IssueError::BadFee(gated))
            );
        }
        let mut creating_v2 = creating.clone();
        creating_v2.version = 2;
        assert_eq!(
            build_mint(&kc, &mint_req(&creating_v2), &sign),
            Err(IssueError::WrongTxShape {
                version: 2,
                tx_type: 8,
                want: 8
            })
        );
        assert_eq!(
            check_mint(&kc, &good, &creating_v2, 0, 100),
            Err(IssueError::WrongTxShape {
                version: 2,
                tx_type: 8,
                want: 8
            })
        );
    }

    fn vector(name: &str) -> serde_json::Value {
        let path = format!(
            "{}/../rl-primitives/tests/vectors/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).expect("vector file"))
            .expect("vector json")
    }

    fn decode_hex_tx(hex: &str) -> RawTx {
        let raw: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
            .collect();
        let mut d = Decoder::new(&raw);
        let tx = RawTx::decode(&mut d).expect("raw tx decodes");
        assert!(d.is_finished());
        tx
    }

    /// Core's own two mints (P6-AS1's regtest capture) pass the mint check
    /// with the supply Core had before each, and fail with any other: the
    /// sign string, the signed-message digest and the recovery agree with
    /// Core.
    #[test]
    fn cores_own_mints_pass_the_mint_check() {
        let create = vector("asset_create_regtest.json");
        let mint = vector("asset_mint_regtest.json");
        let creating = decode_hex_tx(create["raw_hex"].as_str().expect("raw_hex"));
        assert_eq!(
            Some(creating.txid().to_display_hex().as_str()),
            mint["asset_id"].as_str()
        );
        for key in ["mint1", "mint2"] {
            let tx = decode_hex_tx(mint[format!("{key}_raw_hex")].as_str().expect("raw hex"));
            let supply = mint[format!("{key}_supply_before")]
                .as_u64()
                .expect("supply");
            let fee = mint[format!("{key}_core_fee")].as_u64().expect("fee") as u16;
            assert_eq!(
                check_mint_tx(&tx, &creating, supply, fee, &Params::REGTEST),
                Ok(()),
                "{key}"
            );
            assert_eq!(
                check_mint_tx(&tx, &creating, supply + 1, fee, &Params::REGTEST),
                Err(IssueError::MintSignature),
                "{key}"
            );
        }
    }
}
