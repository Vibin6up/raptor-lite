//! Asset create — the core flow (P6-AS4; asset-create spec, card A4).
//!
//! [`draft_asset_create`] turns the form ([`AssetCreateRequest`]) into a
//! reviewable draft in this order, every refusal one of the spec's
//! sentences (section 4) and every one before a coin is picked:
//!
//! 1. the form rules of spec 1.4 (name, reserved name, amount, mints,
//!    decimals, IPFS hash);
//! 2. a watch-only wallet (S-R6);
//! 3. the fee gate ([`gate_fee`]): the stored spork-22 row's asset byte,
//!    read like the futures one (no row S-R1, 0 S-R2, above
//!    [`ASSET_FEE_CAP_RTM`] S-R3) — no network request, no per-block work;
//! 4. the owner (an HD receive address, an imported key, or a new receive
//!    address) and the target (the owner, or any P2PKH address — Core
//!    decides whether it is the wallet's own);
//! 5. the coins: RTM only, one change output always (S-R5 when they cannot
//!    pay the fee).
//!
//! The draft binds `inputs − outputs = miner fee + fee × COIN` exactly, and
//! the reviewed copy keeps the type-8 payload, so `check_against_draft`
//! compares the signed payload with it field for field.
//!
//! At confirm ([`sign_create`], from `send::prepare_confirm`) the fee is read
//! again (a different value refuses, S-R4), the tx is built by A3's
//! `build_new_asset_with` and checked by `verify_new_asset`, whose owner-key
//! check signs with A2's compact signer (`rl_primitives::ecdsa::sign_compact`)
//! through its ONE wiring point, [`owner_check_signer`].
//!
//! A create goes out to one peer first ([`crate::broadcast::P2pBroadcaster`],
//! `rl_spv::broadcast::broadcast_one_first`); [`after_broadcast`] turns the
//! peer's refusal into S-E1/S-E2/S-E6 and labels a new owner address.

use rl_primitives::asset_tx::{NewAssetTx, is_valid_root_name};
use rl_primitives::hash::Hash160;
use rl_primitives::tx::{RawTx, TxOut, TxType, inputs_hash};
use rl_store::WalletDb;
use rl_wallet::builder::asset_issue::{
    CompactSigner, IssueError, NewAssetRequest, build_new_asset_with, new_asset_payload,
    verify_new_asset,
};
use rl_wallet::builder::{KeyPath, KeySource, PrevOut, SignedTx, SpendInput};
use rl_wallet::coinselect::{self, Coin};
use rl_wallet::keys::{ImportedAccount, Keychain};

use crate::Address;
use crate::api::{
    AssetCreateDraft, AssetCreateRequest, AssetOwnerChoice, CoreError, Draft, DraftId, OwnerChoice,
    TargetChoice,
};
use crate::send::{self, COIN, DerivedChain, DraftTarget, ScriptViewLike};
use crate::wallet_runtime::{CHAIN_EXTERNAL, CoreRuntime, DEFAULT_ACCOUNT};

/// The highest spork-22 asset fee this wallet pays, in whole RTM (spec
/// section 0: the payload's fee field is a byte; anything above is a
/// refusal, S-R3).
pub const ASSET_FEE_CAP_RTM: u32 = 255;

/// The most whole units one mint may issue (spec 1.4).
pub const MAX_AMOUNT_PER_MINT: u64 = 21_000_000_000;

/// The label the owner picker gives receive index 0.
pub const FIRST_OWNER_LABEL: &str = "Your first address";

/// The root names Core reserves (`assets.cpp` `IsAssetNameValid`): the
/// same four `rl_primitives::asset_tx::is_valid_root_name` refuses, listed
/// here so the form can name the reason.
const RESERVED_NAMES: [&str; 4] = ["RTM", "RAPTOREUM", "WRTM", "RTMCOIN"];

/// Spec 1.4 form refusals (the GUI shows the same text under the field).
const BAD_NAME: &str = "Use 3 to 128 characters: A-Z, 0-9, dot or underscore.";
const RESERVED_NAME: &str = "This name is reserved.";
const BAD_AMOUNT: &str = "Enter a whole number from 1 to 21,000,000,000.";
const BAD_MINTS: &str = "Enter a number from 1 to 65535.";
const BAD_DECIMALS: &str = "Enter 0 to 8.";
const LONG_REFERENCE: &str = "The IPFS hash is too long (128 characters at most).";

/// S-R1: no spork-22 row yet (unknown is not zero).
pub const S_R1: &str =
    "The wallet doesn't know the network's asset fee yet. Wait for sync to finish, then try again.";
/// S-R2: the spork is off, or its asset byte is 0.
pub const S_R2: &str = "The network has asset creation switched off right now. Try again later.";
/// S-R4: the fee read at confirm is not the reviewed one.
pub const S_R4: &str =
    "The asset fee changed while you were reviewing. Nothing was sent. Review again.";
/// S-R6: a watch-only wallet holds no key to sign with.
pub const S_R6: &str = "This is a watch-only wallet, so it can't create or mint assets.";
/// S-R7: the owner-key check failed.
pub const S_R7: &str = "The wallet could not confirm it holds the owner key. Nothing was sent.";
/// S-E2: the peer refused the fee.
pub const S_E2: &str =
    "The network's asset fee just changed. Nothing was spent. Try again in a minute.";
/// The owner is not an address this wallet can sign for.
pub const NOT_OWN_OWNER: &str = "The owner must be one of this wallet's own addresses.";
/// A typed target that is not a P2PKH address of this network.
pub const BAD_TARGET: &str = "Enter a valid RTM address to receive the minted units.";
/// `OwnerChoice::New` in a wallet of imported keys only.
pub const NO_NEW_ADDRESS: &str =
    "This wallet has only imported keys, so it has no new address. Pick one of its addresses.";

/// S-R3 (the fee in the text).
fn above_cap(fee: u32) -> String {
    format!(
        "The network's asset fee is {fee} RTM, above this wallet's limit of {ASSET_FEE_CAP_RTM} RTM. Nothing was sent."
    )
}

/// S-R5 (the fee in the text).
fn not_enough(fee: u16) -> String {
    format!("Not enough RTM. You need {fee} RTM for the fee.")
}

fn refuse(text: impl Into<String>) -> CoreError {
    CoreError::Other(text.into())
}

/// What a stored create draft signs at confirm: the A3 request (the gated
/// fee, the owner's key source, the target), the type-8 payload the user
/// reviewed (its `inputsHash` over no inputs: the check takes it from the
/// signed inputs), and the label a new owner address gets once the create
/// is out.
#[derive(Debug)]
pub(crate) struct IssueOp {
    pub(crate) req: NewAssetRequest,
    pub(crate) payload: NewAssetTx,
    pub(crate) owner_label: Option<(Address, String)>,
}

/// The fee gate (spec section 2): the spork-22 asset byte in whole RTM.
/// `None` (no row) is S-R1, `0` (off, or the byte is 0) S-R2, above
/// [`ASSET_FEE_CAP_RTM`] S-R3.
pub(crate) fn gate_fee(fee: Option<u32>) -> Result<u16, CoreError> {
    match fee {
        None => Err(refuse(S_R1)),
        Some(0) => Err(refuse(S_R2)),
        Some(f) if f > ASSET_FEE_CAP_RTM => Err(refuse(above_cap(f))),
        Some(f) => u16::try_from(f).map_err(|_| refuse(above_cap(f))),
    }
}

/// Spec 1.4: the form rules, before anything else is read.
fn validate(req: &AssetCreateRequest) -> Result<(), CoreError> {
    if RESERVED_NAMES.contains(&req.name.as_str()) {
        return Err(refuse(RESERVED_NAME));
    }
    if !is_valid_root_name(&req.name) {
        return Err(refuse(BAD_NAME));
    }
    if !(1..=MAX_AMOUNT_PER_MINT).contains(&req.amount_per_mint) {
        return Err(refuse(BAD_AMOUNT));
    }
    if !(1..=u32::from(u16::MAX)).contains(&req.max_mints) {
        return Err(refuse(BAD_MINTS));
    }
    if req.decimals > 8 {
        return Err(refuse(BAD_DECIMALS));
    }
    if req.reference_hash.len() > 128 {
        return Err(refuse(LONG_REFERENCE));
    }
    Ok(())
}

/// Watch-only: the wallet is open (its vault unlocked) but holds no
/// private key — no keychain and no imported key.
fn is_watch_only(rt: &CoreRuntime) -> bool {
    rt.is_unlocked()
        && rt.keychain.is_none()
        && rt
            .imported
            .as_ref()
            .is_none_or(|a| a.keys().next().is_none())
}

/// The key hash of receive index `index`.
fn receive_hash(kc: &Keychain, index: u32) -> Result<Hash160, CoreError> {
    let pk = kc
        .pubkey_at(DEFAULT_ACCOUNT, false, index)
        .map_err(crate::core::map_key)?;
    Ok(Hash160::of(&pk.serialize()))
}

/// The receive index of a stored external row with this address text.
fn external_row_index(db: &WalletDb, text: &str) -> Result<Option<u32>, CoreError> {
    let row: Option<i64> = match db.conn().query_row(
        "SELECT derivation_index FROM addresses WHERE account = 0 AND chain = ?1 AND address = ?2",
        rusqlite::params![CHAIN_EXTERNAL, text],
        |r| r.get(0),
    ) {
        Ok(i) => Some(i),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(CoreError::Io(e.to_string())),
    };
    Ok(row.and_then(|i| u32::try_from(i).ok()))
}

/// The imported key whose address hash is `h` (its imported form, P4F-4).
fn imported_has(imported: Option<&ImportedAccount>, h: Hash160) -> bool {
    imported.is_some_and(|a| a.keys().any(|k| Hash160::of(&k.public_key_bytes()) == h))
}

/// The resolved owner.
struct Owner {
    address: Address,
    key: KeySource,
    key_id: Hash160,
    /// A new receive address: its index (the change pays it, so the confirm
    /// persists it and it is never handed out again).
    new_index: Option<u32>,
    imported: bool,
}

/// The owner (Q5): a receive address of the HD chain (derived again: its
/// key must give the address) or an imported key's address; `New` takes
/// the next unused receive address (HD only). Watch-only never gets here.
fn resolve_owner(
    rt: &CoreRuntime,
    db: &WalletDb,
    choice: &OwnerChoice,
) -> Result<Owner, CoreError> {
    let text = match choice {
        OwnerChoice::New => {
            let kc = rt.keychain.as_ref().ok_or_else(|| refuse(NO_NEW_ADDRESS))?;
            let index = send::reserve_index(rt, db, DerivedChain::External)?;
            let h = receive_hash(kc, index)?;
            return Ok(Owner {
                address: Address::p2pkh(h),
                key: KeySource::KeyPath(KeyPath {
                    account: DEFAULT_ACCOUNT,
                    internal: false,
                    index,
                }),
                key_id: h,
                new_index: Some(index),
                imported: false,
            });
        }
        OwnerChoice::Address(s) => s.trim(),
    };
    let address = Address::parse(text, &rt.params).map_err(|_| refuse(NOT_OWN_OWNER))?;
    let Address::P2pkh(h) = address else {
        return Err(refuse(NOT_OWN_OWNER));
    };
    let shown = address.display(&rt.params);
    if let Some(kc) = rt.keychain.as_ref()
        && let Some(index) = external_row_index(db, &shown)?
        && receive_hash(kc, index)? == h
    {
        return Ok(Owner {
            address,
            key: KeySource::KeyPath(KeyPath {
                account: DEFAULT_ACCOUNT,
                internal: false,
                index,
            }),
            key_id: h,
            new_index: None,
            imported: false,
        });
    }
    if imported_has(rt.imported.as_ref(), h) {
        return Ok(Owner {
            address,
            key: KeySource::Imported(h),
            key_id: h,
            new_index: None,
            imported: true,
        });
    }
    Err(refuse(NOT_OWN_OWNER))
}

/// The target: the owner, or any P2PKH address of this network (outside
/// the wallet too). Returns the address and whether the wallet holds its
/// key (Core decides, never the caller).
fn resolve_target(
    rt: &CoreRuntime,
    choice: &TargetChoice,
    owner: &Owner,
    ours: &dyn Fn(&str) -> bool,
) -> Result<(Address, Hash160, bool), CoreError> {
    match choice {
        TargetChoice::SameAsOwner => Ok((owner.address.clone(), owner.key_id, true)),
        TargetChoice::Address(s) => {
            let a = Address::parse(s.trim(), &rt.params).map_err(|_| refuse(BAD_TARGET))?;
            let Address::P2pkh(h) = a else {
                return Err(refuse(BAD_TARGET));
            };
            let in_wallet = h == owner.key_id || ours(&a.display(&rt.params));
            Ok((a, h, in_wallet))
        }
    }
}

/// `Core::draft_asset_create` (spec 3.2 steps 1-2): validate, gate, pick
/// RTM coins, store the draft with its [`IssueOp`] and seal what the user
/// reviews. Nothing is signed; a refusal stores nothing.
pub(crate) fn draft_asset_create(
    rt: &mut CoreRuntime,
    req: &AssetCreateRequest,
) -> Result<AssetCreateDraft, CoreError> {
    validate(req)?;
    {
        let db = send::wallet_db(rt)?;
        if is_watch_only(rt) {
            return Err(refuse(S_R6));
        }
        // P6-X77-f1 (P6-AS4 is on main at this card's merge): the same
        // first-scan guard as every other spend entry point — a create
        // issues its mints in this same tx and pays the spork-22 fee, so
        // a wallet whose first scan has not settled refuses here too
        // (the saved flag, not the live line). Checked BEFORE the fee
        // gate: while the first scan runs the fee is still unknown too,
        // and S-R1 must not mask the FirstScanPending refusal.
        if send::first_scan_pending(db)? {
            return Err(CoreError::FirstScanPending);
        }
    }
    let fee = gate_fee(send::spork22_asset_fee_rt(rt))?;
    send::purge_expired_drafts(rt);
    let db = send::wallet_db(rt)?;
    send::require_keys(rt)?;
    let keychain = rt.keychain.as_ref();
    let imported = rt.imported.as_ref();

    let owner = resolve_owner(rt, db, &req.owner)?;
    let keymap = send::keymap(keychain, rt)?;
    let (target, target_h, target_in_wallet) =
        resolve_target(rt, &req.target, &owner, &|a| keymap.contains_key(a))?;

    // `validate` bounds every value: the amount fits i64 (2.1e18 < 9.2e18)
    // and the mint count a u16.
    let amount = i64::try_from(req.amount_per_mint)
        .ok()
        .and_then(|a| a.checked_mul(COIN as i64))
        .ok_or_else(|| refuse(BAD_AMOUNT))?;
    let max_mint_count = u16::try_from(req.max_mints).map_err(|_| refuse(BAD_MINTS))?;
    let issue = NewAssetRequest {
        name: req.name.clone(),
        updatable: req.updatable,
        max_mint_count,
        decimal_point: req.decimals,
        reference_hash: req.reference_hash.clone(),
        amount,
        fee,
        owner: owner.key,
        target: target_h,
    };
    let payload = new_asset_payload(&issue, owner.key_id, &[]);
    let payload_len = payload.to_payload().len();
    let special = u64::from(fee) * COIN;

    // Coins: RTM only (an asset coin never pays a create), sized by their
    // real input form; the rate is the wallet setting or the minimum.
    let ctx = send::DraftContext::load(rt, db)?;
    let coins: Vec<Coin> = ctx.coins().into_iter().filter(Coin::is_spendable).collect();
    let rate = send::resolve_rate(db, None)?;
    // The change: a new owner address takes it (it is then paid, so never
    // handed out again); otherwise a fresh internal address, or the first
    // imported key's address in a wallet of imported keys only.
    let change_index = match owner.new_index {
        Some(i) => i,
        None => send::reserve_index(rt, db, DerivedChain::Internal)?,
    };
    // P6-X78: a coin of every send the network refused in the last 48 h.
    // The selection models a payment of fee + dust beside the change: the
    // real tx has the one change output, so its value is at least dust.
    let refused = crate::refused_sends::groups(rt, db, &coins)?;
    let sel = crate::refused_sends::pick(&refused, |forced: &[Coin]| {
        coinselect::select_future_forced(
            &coins,
            forced,
            special.saturating_add(coinselect::DUST_P2PKH),
            rate,
            Some(change_index),
            payload_len,
        )
    })
    // P6-X88: a locked collateral that would cover it is named; otherwise
    // too few coins is S-R5.
    .map_err(
        |e| match crate::collateral::cover(send::map_select(e), &ctx.locked) {
            CoreError::InsufficientFunds { .. } => refuse(not_enough(fee)),
            other => other,
        },
    )?;
    if !crate::refused_sends::covers_coins(&sel.coins, &refused) {
        return Err(refuse(crate::refused_sends::NOT_COVERED));
    }
    let size = coinselect::coins_tx_size(&sel.coins, 1)
        .saturating_add(payload_len)
        .saturating_add(coinselect::compact_prefix_len(payload_len));
    if !coinselect::fits_standard(size) {
        return Err(CoreError::TxTooLarge {
            coins: sel.coins.len(),
        });
    }
    let miner = coinselect::fee_for_size(rate, size);
    let change = sel
        .inputs_sat
        .checked_sub(special)
        .and_then(|v| v.checked_sub(miner))
        .filter(|v| *v >= coinselect::DUST_P2PKH)
        .ok_or_else(|| refuse(not_enough(fee)))?;

    let (inputs, input_views) = send::match_inputs(
        &ctx,
        &rt.params,
        sel.coins.iter().map(send::wanted),
        "selected coin missing from the ledger",
        &|a| keymap.get(a).copied(),
    )?;
    let (change_addr, dest) = match (owner.new_index, keychain) {
        (Some(index), _) => (
            owner.address.clone(),
            DraftTarget::External {
                index,
                address: owner.address.display(&rt.params),
            },
        ),
        (None, Some(kc)) => {
            let pk = kc
                .pubkey_at(DEFAULT_ACCOUNT, true, change_index)
                .map_err(crate::core::map_key)?;
            let a = Address::p2pkh(Hash160::of(&pk.serialize()));
            let address = a.display(&rt.params);
            (
                a,
                DraftTarget::Internal {
                    index: change_index,
                    address,
                },
            )
        }
        (None, None) => {
            let first = imported
                .and_then(|acc| acc.keys().next())
                .ok_or(CoreError::WalletLocked)?;
            (
                Address::p2pkh(Hash160::of(&first.public_key_bytes())),
                DraftTarget::ImportedAddress,
            )
        }
    };
    let change_script = send::p2pkh_script(&change_addr)?;
    let outputs = vec![TxOut {
        value: change,
        script: change_script.clone(),
    }];

    let mut warnings = vec![format!(
        "creating this asset costs {fee} RTM in network fees on top of the miner fee"
    )];
    if !refused.is_empty() {
        warnings.push(crate::broadcast::SPENDS_A_REFUSED_COIN.to_string());
    }
    let owner_label = owner
        .new_index
        .map(|_| (owner.address.clone(), owner_label_text(&req.name)));
    let owner_addr = owner.address.clone();
    let owner_imported = owner.imported;

    let id = send::store_draft(rt, inputs, outputs, Some(dest), None, None);
    send::guard_draft(rt, id);
    if let Some(stored) = rt.drafts.get_mut(&id) {
        stored.issue = Some(IssueOp {
            req: issue,
            payload,
            owner_label,
        });
    }
    let draft = Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|v| send::lift(v, true, None))
            .collect(),
        outputs: vec![send::lift(
            ScriptViewLike {
                script: change_script,
                address: change_addr,
                value: change,
            },
            true,
            None,
        )],
        miner_fee_sats: miner,
        special_fee_sats: Some(special),
        size_bytes: u32::try_from(size).unwrap_or(u32::MAX),
        warnings,
        change_index: Some(0),
        asset_change_index: None,
    };
    let draft = send::seal(rt, draft)?;
    let owner_label = own_label_of(rt, &owner_addr);
    Ok(AssetCreateDraft {
        draft,
        name: req.name.clone(),
        decimals: req.decimals,
        amount_per_mint: req.amount_per_mint,
        max_mints: max_mint_count,
        updatable: req.updatable,
        reference_hash: req.reference_hash.clone(),
        owner: owner_addr,
        owner_label,
        owner_imported,
        target,
        target_in_wallet,
        fee_rtm: u32::from(fee),
    })
}

/// `Owner of NAME`, cut to the 64-character label limit (names are ASCII).
fn owner_label_text(name: &str) -> String {
    let mut s = format!("Owner of {name}");
    s.truncate(64);
    s
}

/// The own-address label of `a`, if it has one (a read failure is no
/// label: the review sheet shows the address).
fn own_label_of(rt: &CoreRuntime, a: &Address) -> Option<String> {
    rt.own_labels()
        .ok()?
        .into_iter()
        .find_map(|(x, l)| (x == *a).then_some(l))
}

/// `Core::asset_owner_choices`: the addresses the wallet can sign an
/// asset's owner key with — `Your first address` (receive index 0, or the
/// current receive address when none is stored; a wallet of imported keys
/// only: its first imported address) first, then the other stored receive
/// addresses by index, then the imported keys' addresses. Change addresses
/// are never offered.
pub(crate) fn asset_owner_choices(
    rt: &mut CoreRuntime,
) -> Result<Vec<AssetOwnerChoice>, CoreError> {
    send::wallet_db(rt)?;
    if is_watch_only(rt) {
        return Err(refuse(S_R6));
    }
    send::require_keys(rt)?;
    let labels = rt.own_labels().unwrap_or_default();
    let label = |a: &Address| labels.iter().find_map(|(x, l)| (x == a).then(|| l.clone()));
    let first = if rt.keychain.is_some() {
        match first_receive_row(rt)? {
            Some(a) => a,
            None => rt.current_receive_address()?,
        }
    } else {
        rt.current_receive_address()?
    };
    let mut out = vec![AssetOwnerChoice {
        address: first.clone(),
        label: Some(FIRST_OWNER_LABEL.to_string()),
        first: true,
        imported: imported_has(rt.imported.as_ref(), hash_of(&first)),
    }];
    if let Some(kc) = rt.keychain.as_ref() {
        let db = send::wallet_db(rt)?;
        for (index, text) in external_rows(db)? {
            let Ok(a) = Address::parse(&text, &rt.params) else {
                continue;
            };
            // Offered only when the key at the row's index gives it.
            if a == first || receive_hash(kc, index).ok() != Some(hash_of(&a)) {
                continue;
            }
            out.push(AssetOwnerChoice {
                label: label(&a),
                address: a,
                first: false,
                imported: false,
            });
        }
    }
    if let Some(acc) = rt.imported.as_ref() {
        for key in acc.keys() {
            let a = Address::p2pkh(Hash160::of(&key.public_key_bytes()));
            if out.iter().any(|c| c.address == a) {
                continue;
            }
            out.push(AssetOwnerChoice {
                label: label(&a),
                address: a,
                first: false,
                imported: true,
            });
        }
    }
    Ok(out)
}

fn hash_of(a: &Address) -> Hash160 {
    match a {
        Address::P2pkh(h) => *h,
        _ => Hash160::ZERO,
    }
}

/// The stored receive address at index 0 (Consolidate's "Your first
/// address" rule, consolidation spec §2.2).
fn first_receive_row(rt: &CoreRuntime) -> Result<Option<Address>, CoreError> {
    let db = send::wallet_db(rt)?;
    Ok(external_rows(db)?
        .into_iter()
        .find(|(i, _)| *i == 0)
        .and_then(|(_, s)| Address::parse(&s, &rt.params).ok()))
}

/// Every stored receive row `(index, address)`, lowest index first.
fn external_rows(db: &WalletDb) -> Result<Vec<(u32, String)>, CoreError> {
    let io = |e: rusqlite::Error| CoreError::Io(e.to_string());
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT derivation_index, address FROM addresses \
             WHERE account = 0 AND chain = ?1 ORDER BY derivation_index",
        )
        .map_err(io)?;
    let rows = stmt
        .query_map(rusqlite::params![CHAIN_EXTERNAL], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(io)?;
    let mut out = Vec::new();
    for row in rows {
        let (i, s) = row.map_err(io)?;
        if let Ok(i) = u32::try_from(i) {
            out.push((i, s));
        }
    }
    Ok(out)
}

/// THE wiring point for the owner-key check's compact signer: card A2's
/// `rl_primitives::ecdsa::sign_compact` (Core's `CKey::SignCompact`). No
/// other signer exists in product code; tests pass their own to
/// [`sign_create_with`].
fn owner_check_signer() -> CompactSigner<'static> {
    &rl_primitives::ecdsa::sign_compact
}

/// The sign half of a create (from `send::prepare_confirm`, after its
/// staleness and change checks): the fee read again must be the reviewed
/// one (S-R4), then A3 builds and signs, and `verify_new_asset` checks the
/// result (the owner-key check fails as S-R7). The draft is already
/// removed by the caller: a refusal drops it.
#[allow(clippy::too_many_arguments)] // the confirm's parts, all borrowed
pub(crate) fn sign_create(
    op: &IssueOp,
    fee_now: Option<u32>,
    inputs: &[SpendInput],
    outputs: &[TxOut],
    prevouts: &[PrevOut],
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
) -> Result<SignedTx, CoreError> {
    if fee_now != Some(u32::from(op.req.fee)) {
        return Err(refuse(S_R4));
    }
    sign_create_with(
        op,
        inputs,
        outputs,
        prevouts,
        keychain,
        imported,
        owner_check_signer(),
    )
}

/// [`sign_create`] after the fee check, with the owner-key check's signer
/// as a parameter (product code passes [`owner_check_signer`]'s).
fn sign_create_with(
    op: &IssueOp,
    inputs: &[SpendInput],
    outputs: &[TxOut],
    prevouts: &[PrevOut],
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
    signer: CompactSigner<'_>,
) -> Result<SignedTx, CoreError> {
    let [change] = outputs else {
        return Err(send::mismatch(format!(
            "an asset create has one output, the draft has {}",
            outputs.len()
        )));
    };
    let signed =
        build_new_asset_with(inputs, change, &op.req, keychain, imported).map_err(map_issue)?;
    verify_new_asset(&signed.tx, prevouts, &op.req, keychain, imported, signer)
        .map_err(map_issue)?;
    Ok(signed)
}

/// A3's refusals: the owner-key ones are S-R7, the rest a draft mismatch
/// (nothing is sent either way).
fn map_issue(e: IssueError) -> CoreError {
    match e {
        IssueError::OwnerKeyUnavailable
        | IssueError::OwnerMismatch
        | IssueError::OwnerKeyCheck
        | IssueError::Signer(_) => refuse(S_R7),
        IssueError::Build(b) => send::map_build(b),
        other => send::mismatch(other),
    }
}

/// `check_against_draft`'s create branch: the signed tx is a type-8 create
/// whose payload is exactly the reviewed one (its `inputsHash` over the
/// signed inputs, which the caller binds to the draft's coins), in its one
/// encoding, carrying the reviewed special fee.
pub(crate) fn check_reviewed_payload(
    tx: &RawTx,
    special_fee_sats: u64,
    expected: Option<&NewAssetTx>,
) -> Result<(), CoreError> {
    let Some(expected) = expected else {
        return Err(send::mismatch("the draft shows no asset payload"));
    };
    if tx.tx_type != u16::from(TxType::NewAsset.to_u8()) {
        return Err(send::mismatch(
            "the draft shows an asset creation, the transaction is not one",
        ));
    }
    let p = NewAssetTx::from_payload(&tx.extra_payload)
        .map_err(|e| send::mismatch(format!("the asset payload does not decode: {e}")))?;
    if p.to_payload() != tx.extra_payload {
        return Err(send::mismatch(
            "the asset payload is not in its one encoding",
        ));
    }
    let carried = u64::from(p.fee).saturating_mul(COIN);
    if carried != special_fee_sats {
        return Err(send::mismatch(format!(
            "a special fee of {carried} sats where the draft shows {special_fee_sats}"
        )));
    }
    let want = NewAssetTx {
        inputs_hash: inputs_hash(&tx.inputs),
        ..expected.clone()
    };
    if p != want {
        return Err(send::mismatch(
            "the asset payload is not the one the draft shows",
        ));
    }
    Ok(())
}

/// After a create's broadcast returned (called by `Core::confirm` and
/// `confirm_unlocked` while the in-flight entry still names the draft): a
/// create that went out labels its new owner address `Owner of NAME` (a
/// label the user set is kept; a failed write is ignored — the create is
/// out). A refusal becomes the spec's sentence (S-E1 duplicate name, S-E2
/// fee, S-E6 anything else), returned to replace the reason; the undo of
/// the record already ran in the broadcaster. Never a retry. Any other
/// draft, or any other error, is `None` (unchanged).
pub(crate) fn after_broadcast(
    rt: &mut CoreRuntime,
    draft: DraftId,
    sent: &Result<rl_primitives::tx::Txid, CoreError>,
) -> Option<CoreError> {
    let op = rt
        .drafts
        .get(&draft)
        .filter(|d| d.confirming)
        .and_then(|d| d.issue.as_ref())?;
    let name = op.req.name.clone();
    let owner_label = op.owner_label.clone();
    match sent {
        Ok(_) => {
            if let Some((addr, text)) = owner_label
                && own_label_of(rt, &addr).is_none()
            {
                let _ = rt.set_label(&addr, Some(&text), false);
            }
            None
        }
        Err(CoreError::BroadcastRejected { reason, fee }) => Some(CoreError::BroadcastRejected {
            reason: reject_sentence(&name, reason),
            fee: *fee,
        }),
        Err(_) => None,
    }
}

/// Spec 3.5: the peer's reject text → the user's sentence.
fn reject_sentence(name: &str, reason: &str) -> String {
    if reason.contains("bad-assets-dup-name") {
        format!(
            "The name {name} already exists on the network. Nothing was spent. Pick another name and try again."
        )
    } else if reason.contains("wrong-future-fee") {
        S_E2.to_string()
    } else {
        format!("The network did not accept this. Nothing was spent. ({reason})")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test assertions
mod tests {
    use super::*;
    use bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
    use rl_primitives::ecdsa::EcdsaError;
    use rl_primitives::network::Params;
    use rl_primitives::tx::OutPoint;

    fn test_sign(
        digest: &[u8; 32],
        secret: &SecretKey,
        compressed: bool,
    ) -> Result<[u8; 65], EcdsaError> {
        let sig = Secp256k1::signing_only()
            .sign_ecdsa_recoverable(&Message::from_digest(*digest), secret);
        let (recid, rs) = sig.serialize_compact();
        let mut out = [0u8; 65];
        out[0] = 27 + recid.to_i32() as u8 + if compressed { 4 } else { 0 };
        out[1..].copy_from_slice(&rs);
        Ok(out)
    }

    fn sign_other(
        digest: &[u8; 32],
        _s: &SecretKey,
        compressed: bool,
    ) -> Result<[u8; 65], EcdsaError> {
        test_sign(
            digest,
            &SecretKey::from_slice(&[0x77; 32]).unwrap(),
            compressed,
        )
    }

    /// One HD create over one 150 RTM coin on receive index 0, change to
    /// receive index 1; the gated fee 100 RTM.
    fn fixture() -> (Keychain, IssueOp, Vec<SpendInput>, Vec<TxOut>, Vec<PrevOut>) {
        let kc = Keychain::from_seed(&[0x2A; 32], &Params::REGTEST).unwrap();
        let h0 = receive_hash(&kc, 0).unwrap();
        let h1 = receive_hash(&kc, 1).unwrap();
        let input = SpendInput {
            outpoint: OutPoint {
                txid: rl_primitives::hash::Hash256::of(b"coin"),
                vout: 0,
            },
            value: 150 * COIN,
            prev_script: send::p2pkh_script(&Address::p2pkh(h0)).unwrap(),
            key_source: KeySource::KeyPath(KeyPath {
                account: 0,
                internal: false,
                index: 0,
            }),
        };
        let req = NewAssetRequest {
            name: "UNIT".into(),
            updatable: false,
            max_mint_count: 3,
            decimal_point: 2,
            reference_hash: String::new(),
            amount: 10 * COIN as i64,
            fee: 100,
            owner: input.key_source,
            target: h0,
        };
        let payload = new_asset_payload(&req, h0, &[]);
        let change = TxOut {
            value: 150 * COIN - 100 * COIN - 400,
            script: send::p2pkh_script(&Address::p2pkh(h1)).unwrap(),
        };
        let prevouts = vec![PrevOut {
            value: input.value,
            script: input.prev_script.clone(),
        }];
        let op = IssueOp {
            req,
            payload,
            owner_label: None,
        };
        (kc, op, vec![input], vec![change], prevouts)
    }

    #[test]
    fn gate_refuses_unknown_off_and_above_the_cap() {
        let msg = |r: Result<u16, CoreError>| match r {
            Err(CoreError::Other(m)) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(msg(gate_fee(None)), S_R1);
        assert_eq!(msg(gate_fee(Some(0))), S_R2);
        assert_eq!(
            msg(gate_fee(Some(256))),
            "The network's asset fee is 256 RTM, above this wallet's limit of 255 RTM. Nothing was sent."
        );
        assert_eq!(gate_fee(Some(255)).unwrap(), 255);
        assert_eq!(gate_fee(Some(100)).unwrap(), 100);
        assert_eq!(gate_fee(Some(1)).unwrap(), 1);
    }

    /// The product path: the reviewed fee, A2's wired signer, and a create
    /// whose payload is the reviewed one.
    #[test]
    fn the_wired_signer_signs_and_checks_a_create() {
        let (kc, op, inputs, outputs, prevouts) = fixture();
        let signed = sign_create(
            &op,
            Some(100),
            &inputs,
            &outputs,
            &prevouts,
            Some(&kc),
            None,
        )
        .unwrap();
        check_reviewed_payload(&signed.tx, 100 * COIN, Some(&op.payload)).unwrap();
    }

    #[test]
    fn fee_changed_at_confirm_refuses_before_signing() {
        let (kc, op, inputs, outputs, prevouts) = fixture();
        for now in [Some(101), Some(0), None] {
            let e =
                sign_create(&op, now, &inputs, &outputs, &prevouts, Some(&kc), None).unwrap_err();
            assert!(
                matches!(e, CoreError::Other(ref m) if m == S_R4),
                "{now:?}: {e:?}"
            );
        }
    }

    #[test]
    fn owner_key_check_failure_is_s_r7() {
        let (kc, op, inputs, outputs, prevouts) = fixture();
        let e = sign_create_with(
            &op,
            &inputs,
            &outputs,
            &prevouts,
            Some(&kc),
            None,
            &sign_other,
        )
        .unwrap_err();
        assert!(matches!(e, CoreError::Other(ref m) if m == S_R7), "{e:?}");
    }

    #[test]
    fn a_signed_create_matches_its_reviewed_payload_and_tampering_does_not() {
        let (kc, op, inputs, outputs, prevouts) = fixture();
        let signed = sign_create_with(
            &op,
            &inputs,
            &outputs,
            &prevouts,
            Some(&kc),
            None,
            &test_sign,
        )
        .unwrap();
        let tx = signed.tx;
        assert_eq!(tx.tx_type, u16::from(TxType::NewAsset.to_u8()));
        check_reviewed_payload(&tx, 100 * COIN, Some(&op.payload)).unwrap();
        let mismatch = |r: Result<(), CoreError>| matches!(r, Err(CoreError::Other(ref m)) if m.starts_with(send::DRAFT_MISMATCH));
        // The fee the draft showed differs.
        assert!(mismatch(check_reviewed_payload(
            &tx,
            99 * COIN,
            Some(&op.payload)
        )));
        // A reviewed payload with another target.
        let other = NewAssetTx {
            target_address: Hash160::of(b"elsewhere"),
            ..op.payload.clone()
        };
        assert!(mismatch(check_reviewed_payload(
            &tx,
            100 * COIN,
            Some(&other)
        )));
        // No reviewed payload, or a tx of another type.
        assert!(mismatch(check_reviewed_payload(&tx, 100 * COIN, None)));
        let mut plain = tx.clone();
        plain.tx_type = 0;
        assert!(mismatch(check_reviewed_payload(
            &plain,
            100 * COIN,
            Some(&op.payload)
        )));
        // Bytes behind the payload.
        let mut longer = tx;
        longer.extra_payload.push(0);
        assert!(mismatch(check_reviewed_payload(
            &longer,
            100 * COIN,
            Some(&op.payload)
        )));
    }

    #[test]
    fn rejects_become_the_spec_sentences() {
        assert_eq!(
            reject_sentence("GOLD", "tx: bad-assets-dup-name"),
            "The name GOLD already exists on the network. Nothing was spent. Pick another name and try again."
        );
        assert_eq!(
            reject_sentence("GOLD", "bad-txns-wrong-future-fee-or-not-enable"),
            S_E2
        );
        assert_eq!(
            reject_sentence("GOLD", "bad-assets-name"),
            "The network did not accept this. Nothing was spent. (bad-assets-name)"
        );
    }

    /// The confirm's last check binds a create exactly: inputs − outputs =
    /// the reviewed miner fee + fee × COIN, the one change output, and the
    /// reviewed payload. One sat of miner fee off, or another payload, is a
    /// draft mismatch.
    #[test]
    fn check_against_draft_binds_a_create_to_the_satoshi() {
        let (kc, op, inputs, outputs, prevouts) = fixture();
        let signed = sign_create_with(
            &op,
            &inputs,
            &outputs,
            &prevouts,
            Some(&kc),
            None,
            &test_sign,
        )
        .unwrap();
        let spent = vec![(inputs[0].outpoint, inputs[0].value)];
        let reviewed = send::Reviewed {
            outputs: vec![(outputs[0].script.clone(), Some(outputs[0].value))],
            miner_fee_sats: 400,
            special_fee_sats: Some(100 * COIN),
            size_bytes: 400,
            change_outputs: vec![0],
            future_triggers: None,
            asset_create: Some(op.payload.clone()),
        };
        send::check_against_draft(&signed.tx, &spent, &reviewed).unwrap();
        let is_mismatch = |r: Result<(), CoreError>| matches!(r, Err(CoreError::Other(ref m)) if m.starts_with(send::DRAFT_MISMATCH));
        let off_by_one = send::Reviewed {
            miner_fee_sats: 401,
            ..reviewed.clone()
        };
        assert!(is_mismatch(send::check_against_draft(
            &signed.tx,
            &spent,
            &off_by_one
        )));
        let other_payload = send::Reviewed {
            asset_create: Some(NewAssetTx {
                name: "OTHER".into(),
                ..op.payload.clone()
            }),
            ..reviewed.clone()
        };
        assert!(is_mismatch(send::check_against_draft(
            &signed.tx,
            &spent,
            &other_payload
        )));
        // A reviewed create the signed tx is not (a plain draft's copy).
        let not_a_create = send::Reviewed {
            asset_create: None,
            ..reviewed
        };
        assert!(is_mismatch(send::check_against_draft(
            &signed.tx,
            &spent,
            &not_a_create
        )));
    }

    #[test]
    fn owner_label_fits_the_label_limit() {
        assert_eq!(owner_label_text("GOLD"), "Owner of GOLD");
        assert_eq!(owner_label_text(&"A".repeat(128)).len(), 64);
    }
}
