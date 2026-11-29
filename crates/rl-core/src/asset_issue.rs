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
//!
//! **Owned assets and mint (P6-AS5, card A5).** [`owned_assets`] reads the
//! ledger's own type-8 and type-10 rows
//! (`rl_wallet::ledger::issue_query`): an asset is owned when its creating
//! tx is there and its owner key is one this wallet signs with (HD receive
//! row or imported key, [`resolve_owner`]'s rule); its supply count is the
//! mints in a block. [`draft_asset_mint`] refuses (in this order) a
//! watch-only wallet, an asset not owned, a create not in a block, a mint
//! still waiting, every mint used and a wallet not synced (spec R2), then
//! gates the fee and picks RTM coins like a create. Every field of the mint
//! (amount, target, owner, supply) comes from the wallet's own creating tx,
//! whose hash is the asset id — never from the caller. At confirm
//! ([`sign_mint`]) the fee and the mint count are read again, A3's
//! `build_mint_with` signs (the owner key through [`owner_check_signer`])
//! and `verify_mint` checks the result. A confirmed create's verified
//! `asset_meta` row is written once from the raw tx ([`note_verified_meta`]).

use rl_primitives::asset_tx::{MintAssetTx, NewAssetTx, is_valid_root_name};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{AssetTransfer, RawTx, TxOut, TxType, inputs_hash};
use rl_store::WalletDb;
use rl_wallet::builder::asset_issue::{
    CompactSigner, IssueError, MintRequest, NewAssetRequest, build_mint_with, build_new_asset_with,
    mint_output, mint_signed_by_owner, new_asset_payload, verify_mint, verify_new_asset,
};
use rl_wallet::builder::{KeyPath, KeySource, PrevOut, SignedTx, SpendInput};
use rl_wallet::coinselect::{self, Coin};
use rl_wallet::keys::{ImportedAccount, Keychain};
use rl_wallet::ledger::issue_query::{self, StoredCreate};

use crate::Address;
use crate::api::{
    AssetCreateDraft, AssetCreateRequest, AssetMintDraft, AssetOwnerChoice, CoreError, Draft,
    DraftId, OwnedAsset, OwnerChoice, SyncPhase, TargetChoice,
};
use crate::asset_meta::{CachedMeta, MetaSource};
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
/// A mint of an asset this wallet does not own (no creating tx of it in
/// the ledger, or its owner key is not one the wallet holds). Not in the
/// spec's list: the GUI never offers Mint for such an asset.
pub const NOT_OWNED: &str = "This wallet doesn't own this asset, so it can't mint it.";
/// Mint disabled reason: the creating tx is not in a block yet.
pub const WAITING_FIRST_BLOCK: &str = "Waiting for the asset's first block.";
/// Mint disabled reason: a mint of ours is not in a block yet.
pub const MINT_PENDING: &str = "A mint is waiting for a block.";
/// A mint while the wallet is not synced to the tip (spec R2: a supply
/// count that misses a mint is a bad signature). Not in the spec's list.
pub const NOT_SYNCED: &str = "The wallet is still syncing. Wait for sync to finish, then mint.";
/// A mint while the wallet's first scan is not settled (P6-X77): the words
/// of `CoreError::FirstScanPending`, for a mint. Not in the spec's list.
pub const FIRST_SCAN: &str = "The wallet is still syncing. You can mint once it is synced.";
/// The mint count (or the create) changed between the review and the
/// confirm: the reviewed supply count is stale. Not in the spec's list.
pub const MINT_CHANGED: &str =
    "The asset's mints changed while you were reviewing. Nothing was sent. Review again.";
/// S-E3: the peer refused the mint's signature (a stale supply count).
pub const S_E3: &str = "The network did not accept the mint. Nothing was spent. Let the wallet finish syncing, then try again.";
/// S-E5: the creating tx is not in a block on the peer's chain.
pub const S_E5: &str = "The network doesn't have this asset in a block yet. Nothing was spent. Try again after the next block.";

/// Mint disabled reason: every mint used (the count in the text).
fn all_used(max: u16) -> String {
    format!("All {max} mints are used.")
}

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
            // A4 review C7: the all-zero key hash is no one's address (A3's
            // builder refuses it too, as `NullTarget`; refuse it here, with
            // the field's sentence, before any coin is picked).
            if h == Hash160::ZERO {
                return Err(refuse(BAD_TARGET));
            }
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

// ---------------------------------------------------------------------------
// P6-AS5: owned assets and mint

/// What a stored mint draft signs at confirm: the wallet's own creating tx
/// (its hash is the asset id), the supply count the owner signs over
/// (`mints_confirmed × amount / COIN`, spec 1.3), the gated fee and the
/// owner key source. `mints_confirmed` is kept so the confirm can see
/// that the count did not move during the review.
#[derive(Debug)]
pub(crate) struct MintOp {
    pub(crate) creating_tx: RawTx,
    pub(crate) asset_id: String,
    pub(crate) name: String,
    pub(crate) circulating_supply: u64,
    pub(crate) mints_confirmed: u32,
    pub(crate) fee: u16,
    pub(crate) owner: KeySource,
    /// P6-AS7 (A7 review C1): the target's address row as
    /// `(internal, index, address)` when the target is one of this wallet's
    /// derived addresses. The confirm stores it before the broadcast, as it
    /// does the change's: a look-ahead address has no row yet, and the
    /// ledger keeps an output only for an address that has one.
    pub(crate) target_row: Option<(bool, u32, String)>,
}

/// One create of the ledger with its mints.
struct AssetState {
    create: StoredCreate,
    mints_confirmed: u32,
    mint_pending: bool,
}

/// A plain root, manual, non-unique asset with a positive amount: the only
/// kind this wallet creates and the only kind Core lets it mint
/// (providertx.cpp:369-374; A3's `read_creating_tx` refuses the rest).
fn mintable_kind(p: &NewAssetTx) -> bool {
    p.is_root() && p.distribution_type == 0 && !p.is_unique && p.amount > 0
}

/// The ledger's creates of the mintable kind (the query skips a row that
/// does not decode or hash to its txid) with their mints: confirmed = in a
/// block (any origin: the block is the proof); pending = a live mint row
/// naming the asset that is not in a block and is either our own broadcast
/// or signed by the asset's owner over the sign string at the confirmed
/// supply (P6-AS6, A5 review C1). Any peer can hand the wallet an
/// unconfirmed tx that pays one of its addresses; only the owner key can
/// make one that passes Core's mint check, so a junk mint never blocks
/// minting, while the owner's own mint made elsewhere still does.
fn asset_states(db: &WalletDb, params: &crate::Params) -> Result<Vec<AssetState>, CoreError> {
    let ledger = |e: rl_wallet::ledger::LedgerError| CoreError::Io(e.to_string());
    let creates = issue_query::asset_creates(db.conn()).map_err(ledger)?;
    let mints = issue_query::asset_mints(db.conn()).map_err(ledger)?;
    Ok(creates
        .into_iter()
        .filter(|c| mintable_kind(&c.payload))
        .map(|create| {
            let of = || mints.iter().filter(|m| m.asset_id == create.asset_id);
            let confirmed = of().filter(|m| m.confirmed).count();
            let mints_confirmed = u32::try_from(confirmed).unwrap_or(u32::MAX);
            // Core's supply before the next mint (spec 1.3); an overflow
            // (unreachable) signs nothing that could match.
            let supply = u64::from(mints_confirmed).checked_mul(units_per_mint(&create.payload));
            let mint_pending = of().filter(|m| !m.confirmed).any(|m| {
                m.is_own
                    || m.inputs_match
                        && supply.is_some_and(|s| {
                            mint_signed_by_owner(&create.payload, s, &m.payload, params)
                        })
            });
            AssetState {
                mints_confirmed,
                mint_pending,
                create,
            }
        })
        .collect())
}

/// The owner of a create when this wallet signs with its key — an HD
/// receive row whose key gives it, or an imported key ([`resolve_owner`]'s
/// rule); `None` otherwise (fail closed). P6-AS7 (spec R3): after a restore
/// an owner address that was never paid has no row, so the look-ahead
/// window is asked too.
fn own_owner(rt: &CoreRuntime, db: &WalletDb, h: Hash160) -> Result<Option<Owner>, CoreError> {
    let text = Address::p2pkh(h).display(&rt.params);
    match resolve_owner(rt, db, &OwnerChoice::Address(text)) {
        Ok(o) => Ok(Some(o)),
        Err(CoreError::Other(m)) if m == NOT_OWN_OWNER => look_ahead_owner(rt, h),
        Err(e) => Err(e),
    }
}

/// The receive address of hash `h` inside the scan's look-ahead window
/// (derived again: its key must give the hash).
fn look_ahead_owner(rt: &CoreRuntime, h: Hash160) -> Result<Option<Owner>, CoreError> {
    let (Some(kc), Some(wo)) = (rt.keychain.as_ref(), rt.watch_only.as_ref()) else {
        return Ok(None);
    };
    wo.extend_window(false, rt.gap.window(false).end)
        .map_err(crate::core::map_key)?;
    let Some((false, index)) = wo.lookup(&h) else {
        return Ok(None);
    };
    if receive_hash(kc, index)? != h {
        return Ok(None);
    }
    Ok(Some(Owner {
        address: Address::p2pkh(h),
        key: KeySource::KeyPath(KeyPath {
            account: DEFAULT_ACCOUNT,
            internal: false,
            index,
        }),
        key_id: h,
        new_index: None,
        imported: false,
    }))
}

/// Synced to the tip: the live sync follows the tip, no history below the
/// scan start is left unscanned (the rule the CLI line and the GUI pill
/// use, `SyncProgress::uncovered_below`), and the scan itself has settled
/// (P6-AS6, A5 review C2): `SteadyState` is also emitted on a new tip
/// before that round's scan and for a paused scan, so the scan slot must
/// say the stored marker is at the tip with nothing owed (X69's
/// `ScanState::Settled`). Mints are not in filtered blocks, so the
/// full-block catch-up that runs after the scan must owe nothing either
/// ([`catch_up_owed`]).
fn is_synced(rt: &CoreRuntime, db: &WalletDb) -> bool {
    let s = rt.events.snapshot().sync;
    s.phase == SyncPhase::SteadyState
        && s.uncovered_below.is_none()
        && crate::spv::spv_scan_state() == Some(crate::spv::ScanState::Settled)
        && !catch_up_owed(db)
}

/// P6-AS7 (A6 review C5): the full-block catch-up for hidden transactions
/// still has blocks of the startup scan's last 720 (its window) to fetch.
/// Its own record says so: `catchup_unchecked_from` holds the lowest height
/// it has not checked, written before the scan starts and emptied once every
/// one is (`SpvRuntime::persist_catchup_unchecked`). A record that cannot be read
/// counts as owed.
fn catch_up_owed(db: &WalletDb) -> bool {
    !matches!(
        db.settings_get("catchup_unchecked_from"),
        Ok(v) if v.as_deref().is_none_or(str::is_empty)
    )
}

/// Whole units per mint: `amount / COIN`, Core's own integer division for
/// the supply count (spec 1.3).
fn units_per_mint(p: &NewAssetTx) -> u64 {
    u64::try_from(p.amount).unwrap_or(0) / COIN
}

fn is_verified(db: &WalletDb, asset_id: &str) -> bool {
    matches!(
        crate::asset_meta::cache_get(db.conn(), asset_id),
        Ok(Some(ref m)) if m.source == MetaSource::Verified
    )
}

/// Spec 3.4: a create of the ledger that is in a block proves its own
/// metadata (its raw tx hashes to the asset id), so its `asset_meta` row
/// is written as verified from the payload — once: a verified row is never
/// written again. Root assets only (a sub-asset's name is not its payload
/// name). A failed write is ignored: the send gate stays closed and the
/// next read tries again.
fn note_verified_meta(db: &WalletDb, c: &StoredCreate) {
    if !c.confirmed || !c.payload.is_root() || is_verified(db, &c.asset_id) {
        return;
    }
    let p = &c.payload;
    let _ = crate::asset_meta::cache_upsert(
        db.conn(),
        &CachedMeta {
            asset_id: c.asset_id.clone(),
            name: p.name.clone(),
            decimals: Some(p.decimal_point),
            unique: p.is_unique,
            reference_hash: (!p.reference_hash.is_empty()).then(|| p.reference_hash.clone()),
            source: MetaSource::Verified,
        },
    );
}

/// The asset send gate's hook (`send::draft_asset_send`): the verified row
/// of `asset_id` from a confirmed create in the ledger, when none is stored
/// yet ([`note_verified_meta`]). A read failure writes nothing.
pub(crate) fn verify_meta_from_ledger(db: &WalletDb, asset_id: &str) {
    if is_verified(db, asset_id) {
        return;
    }
    if let Ok(creates) = issue_query::asset_creates(db.conn()) {
        for c in creates.iter().filter(|c| c.asset_id == asset_id) {
            note_verified_meta(db, c);
        }
    }
}

/// `Core::owned_assets` (spec 3.4): the ledger's creates whose owner key
/// this wallet signs with, with their mint counts. A watch-only wallet owns
/// none (it signs nothing); a locked one is `WalletLocked`.
pub(crate) fn owned_assets(rt: &CoreRuntime) -> Result<Vec<OwnedAsset>, CoreError> {
    let db = send::wallet_db(rt)?;
    if is_watch_only(rt) {
        return Ok(Vec::new());
    }
    send::require_keys(rt)?;
    let mut out = Vec::new();
    for s in asset_states(db, &rt.params)? {
        let p = &s.create.payload;
        if own_owner(rt, db, p.owner_address)?.is_none() {
            continue;
        }
        note_verified_meta(db, &s.create);
        out.push(OwnedAsset {
            asset_id: s.create.asset_id.clone(),
            name: p.name.clone(),
            decimals: p.decimal_point,
            updatable: p.updatable,
            amount_per_mint: units_per_mint(p),
            max_mints: p.max_mint_count,
            mints_confirmed: s.mints_confirmed,
            mint_pending: s.mint_pending,
            created_confirmed: s.create.confirmed,
            reference_hash: p.reference_hash.clone(),
            owner: Address::p2pkh(p.owner_address),
            target: Address::p2pkh(p.target_address),
        });
    }
    Ok(out)
}

/// `Core::draft_asset_mint` (spec 3.3 steps 1-4): the refusals, the fee
/// gate, RTM coins, then the stored draft with its [`MintOp`] and the
/// sealed review. Every field comes from the wallet's own creating tx.
/// Nothing is signed; a refusal stores nothing.
pub(crate) fn draft_asset_mint(
    rt: &mut CoreRuntime,
    asset_id: &str,
) -> Result<AssetMintDraft, CoreError> {
    let db = send::wallet_db(rt)?;
    if is_watch_only(rt) {
        return Err(refuse(S_R6));
    }
    // P6-X77-f1: as in the create; a first scan has not counted every mint.
    if send::first_scan_pending(db)? {
        return Err(refuse(FIRST_SCAN));
    }
    send::purge_expired_drafts(rt);
    let db = send::wallet_db(rt)?;
    send::require_keys(rt)?;
    // Core prints ids in lower case; a pasted id may not be.
    let wanted = asset_id.trim().to_ascii_lowercase();
    let state = asset_states(db, &rt.params)?
        .into_iter()
        .find(|s| s.create.asset_id == wanted)
        .ok_or_else(|| refuse(NOT_OWNED))?;
    // The creating tx proves itself (spec 3.3 step 2): its hash is the
    // asset id (the query hashed the stored raw; checked again here, where
    // every field of the mint is taken from it).
    if Hash256::from_display_hex(&wanted).ok() != Some(state.create.tx.txid()) {
        return Err(refuse(NOT_OWNED));
    }
    let p = state.create.payload.clone();
    let owner = own_owner(rt, db, p.owner_address)?.ok_or_else(|| refuse(NOT_OWNED))?;
    if !state.create.confirmed {
        return Err(refuse(WAITING_FIRST_BLOCK));
    }
    if state.mint_pending {
        return Err(refuse(MINT_PENDING));
    }
    if state.mints_confirmed >= u32::from(p.max_mint_count) {
        return Err(refuse(all_used(p.max_mint_count)));
    }
    if !is_synced(rt, db) {
        return Err(refuse(NOT_SYNCED));
    }
    let fee = gate_fee(send::spork22_asset_fee_rt(rt))?;
    note_verified_meta(db, &state.create);
    let units = units_per_mint(&p);
    // At most 65535 × 9.2e10: never overflows; checked all the same.
    let circulating_supply = u64::from(state.mints_confirmed)
        .checked_mul(units)
        .ok_or_else(|| refuse(NOT_OWNED))?;

    let keychain = rt.keychain.as_ref();
    let imported = rt.imported.as_ref();
    let keymap = send::keymap(keychain, rt)?;
    let target = Address::p2pkh(p.target_address);
    let target_text = target.display(&rt.params);
    let target_key = if p.target_address == owner.key_id {
        Some(owner.key)
    } else {
        keymap.get(target_text.as_str()).copied()
    };
    let target_in_wallet = target_key.is_some();
    let target_row = match target_key {
        Some(KeySource::KeyPath(k)) => Some((k.internal, k.index, target_text)),
        Some(KeySource::Imported(_)) | None => None,
    };
    let asset_out = mint_output(&p, &wanted).map_err(map_issue)?;
    // The payload's size with its compact signature in place (65 bytes).
    let payload_len = MintAssetTx {
        version: rl_primitives::asset_tx::ASSET_PAYLOAD_VERSION,
        asset_id: wanted.clone(),
        fee,
        inputs_hash: Hash256::ZERO,
        sig: vec![0; 65],
    }
    .to_payload()
    .len();
    // The asset output is larger than the P2PKH output the size model
    // counts for the payment.
    let asset_out_len = 8usize
        .saturating_add(coinselect::compact_prefix_len(asset_out.script.len()))
        .saturating_add(asset_out.script.len());
    let extra_out = asset_out_len.saturating_sub(coinselect::OUTPUT_SIZE_P2PKH);
    let special = u64::from(fee) * COIN;

    // Coins: RTM only (an asset coin never pays a mint), as for a create.
    let ctx = send::DraftContext::load(rt, db)?;
    let coins: Vec<Coin> = ctx.coins().into_iter().filter(Coin::is_spendable).collect();
    let rate = send::resolve_rate(db, None)?;
    let change_index = send::reserve_index(rt, db, DerivedChain::Internal)?;
    // P6-X78 and P6-X88 as for a create.
    let refused = crate::refused_sends::groups(rt, db, &coins)?;
    let sel = crate::refused_sends::pick(&refused, |forced: &[Coin]| {
        coinselect::select_future_forced(
            &coins,
            forced,
            special.saturating_add(coinselect::DUST_P2PKH),
            rate,
            Some(change_index),
            payload_len.saturating_add(extra_out),
        )
    })
    .map_err(
        |e| match crate::collateral::cover(send::map_select(e), &ctx.locked) {
            CoreError::InsufficientFunds { .. } => refuse(not_enough(fee)),
            other => other,
        },
    )?;
    if !crate::refused_sends::covers_coins(&sel.coins, &refused) {
        return Err(refuse(crate::refused_sends::NOT_COVERED));
    }
    let size = coinselect::coins_tx_size(&sel.coins, 2)
        .saturating_add(extra_out)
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
    // The change: a fresh internal address, or the first imported key's
    // address in a wallet of imported keys only.
    let (change_addr, dest) = match keychain {
        Some(kc) => {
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
        None => {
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
    let outputs = vec![
        asset_out.clone(),
        TxOut {
            value: change,
            script: change_script.clone(),
        },
    ];
    let transfer = AssetTransfer {
        asset_id: wanted.clone(),
        is_unique: false,
        unique_id: None,
        amount: p.amount,
    };
    let mut warnings = vec![format!(
        "minting costs {fee} RTM in network fees on top of the miner fee"
    )];
    if !refused.is_empty() {
        warnings.push(crate::broadcast::SPENDS_A_REFUSED_COIN.to_string());
    }
    let owner_addr = owner.address.clone();
    let owner_imported = owner.imported;
    let mints_confirmed = state.mints_confirmed;

    let id = send::store_draft(rt, inputs, outputs, Some(dest), None, None);
    send::guard_draft(rt, id);
    if let Some(stored) = rt.drafts.get_mut(&id) {
        stored.mint = Some(MintOp {
            creating_tx: state.create.tx,
            asset_id: wanted.clone(),
            name: p.name.clone(),
            circulating_supply,
            mints_confirmed,
            fee,
            owner: owner.key,
            target_row,
        });
    }
    let draft = Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|v| send::lift(v, true, None))
            .collect(),
        outputs: vec![
            send::lift(
                ScriptViewLike {
                    script: asset_out.script,
                    address: target.clone(),
                    value: 0,
                },
                target_in_wallet,
                Some(transfer),
            ),
            send::lift(
                ScriptViewLike {
                    script: change_script,
                    address: change_addr,
                    value: change,
                },
                true,
                None,
            ),
        ],
        miner_fee_sats: miner,
        special_fee_sats: Some(special),
        size_bytes: u32::try_from(size).unwrap_or(u32::MAX),
        warnings,
        change_index: Some(1),
        asset_change_index: None,
    };
    let draft = send::seal(rt, draft)?;
    let owner_label = own_label_of(rt, &owner_addr);
    Ok(AssetMintDraft {
        draft,
        asset_id: wanted,
        name: p.name,
        decimals: p.decimal_point,
        amount_per_mint: units,
        mint_number: mints_confirmed.saturating_add(1),
        max_mints: p.max_mint_count,
        owner: owner_addr,
        owner_label,
        owner_imported,
        target,
        target_in_wallet,
        fee_rtm: u32::from(fee),
    })
}

/// The sign half of a mint (from `send::prepare_confirm`, after its
/// staleness and change checks): the fee read again must be the reviewed
/// one (S-R4); the asset must still be in a block with the reviewed mint
/// count and no mint waiting, and the wallet synced (a moved count would
/// sign a stale supply: [`MINT_CHANGED`], [`NOT_SYNCED`]); then A3 builds
/// and signs and `verify_mint` checks the result. The draft is already
/// removed by the caller: a refusal drops it.
pub(crate) fn sign_mint(
    rt: &CoreRuntime,
    op: &MintOp,
    inputs: &[SpendInput],
    outputs: &[TxOut],
    prevouts: &[PrevOut],
) -> Result<SignedTx, CoreError> {
    if send::spork22_asset_fee_rt(rt) != Some(u32::from(op.fee)) {
        return Err(refuse(S_R4));
    }
    let db = send::wallet_db(rt)?;
    let unchanged = asset_states(db, &rt.params)?.into_iter().any(|s| {
        s.create.asset_id == op.asset_id
            && s.create.confirmed
            && !s.mint_pending
            && s.mints_confirmed == op.mints_confirmed
    });
    if !unchanged {
        return Err(refuse(MINT_CHANGED));
    }
    if !is_synced(rt, db) {
        return Err(refuse(NOT_SYNCED));
    }
    sign_mint_with(
        op,
        inputs,
        outputs,
        prevouts,
        &rt.params,
        rt.keychain.as_ref(),
        rt.imported.as_ref(),
        owner_check_signer(),
    )
}

/// [`sign_mint`] after its checks, with the owner's compact signer as a
/// parameter (product code passes [`owner_check_signer`]'s).
#[allow(clippy::too_many_arguments)] // the confirm's parts, all borrowed
fn sign_mint_with(
    op: &MintOp,
    inputs: &[SpendInput],
    outputs: &[TxOut],
    prevouts: &[PrevOut],
    params: &rl_primitives::network::Params,
    keychain: Option<&Keychain>,
    imported: Option<&ImportedAccount>,
    signer: CompactSigner<'_>,
) -> Result<SignedTx, CoreError> {
    let [_, change] = outputs else {
        return Err(send::mismatch(format!(
            "an asset mint has two outputs, the draft has {}",
            outputs.len()
        )));
    };
    let req = MintRequest {
        creating_tx: &op.creating_tx,
        circulating_supply: op.circulating_supply,
        fee: op.fee,
        owner: op.owner,
    };
    let signed = build_mint_with(inputs, change, &req, params, signer, keychain, imported)
        .map_err(map_issue)?;
    verify_mint(
        &signed.tx,
        prevouts,
        &op.creating_tx,
        op.circulating_supply,
        op.fee,
        params,
    )
    .map_err(map_issue)?;
    Ok(signed)
}

/// `check_against_draft`'s mint branch: the signed tx is a version-3
/// type-10 mint whose payload (in its one encoding) names the reviewed
/// asset, carries the reviewed special fee and hashes the signed inputs
/// (which the caller binds to the draft's coins). The outputs — the asset
/// output and the change — are compared with the review by the caller.
pub(crate) fn check_reviewed_mint(
    tx: &RawTx,
    special_fee_sats: u64,
    asset_id: Option<&str>,
) -> Result<(), CoreError> {
    let Some(asset_id) = asset_id else {
        return Err(send::mismatch("the draft shows no asset to mint"));
    };
    if tx.version != 3 || tx.tx_type != u16::from(TxType::MintAsset.to_u8()) {
        return Err(send::mismatch(
            "the draft shows an asset mint, the transaction is not one",
        ));
    }
    let p = MintAssetTx::from_payload(&tx.extra_payload)
        .map_err(|e| send::mismatch(format!("the mint payload does not decode: {e}")))?;
    if p.to_payload() != tx.extra_payload {
        return Err(send::mismatch(
            "the mint payload is not in its one encoding",
        ));
    }
    if p.version != rl_primitives::asset_tx::ASSET_PAYLOAD_VERSION {
        return Err(send::mismatch(format!(
            "a mint payload of version {}",
            p.version
        )));
    }
    let carried = u64::from(p.fee).saturating_mul(COIN);
    if carried != special_fee_sats {
        return Err(send::mismatch(format!(
            "a special fee of {carried} sats where the draft shows {special_fee_sats}"
        )));
    }
    if p.asset_id != asset_id {
        return Err(send::mismatch(
            "the mint names another asset than the draft",
        ));
    }
    if p.inputs_hash != inputs_hash(&tx.inputs) {
        return Err(send::mismatch(
            "the mint payload's inputs hash is not the inputs'",
        ));
    }
    Ok(())
}

/// THE wiring point for the owner-key check's compact signer: card A2's
/// `rl_primitives::ecdsa::sign_compact` (Core's `CKey::SignCompact`). No
/// other signer exists in product code; tests pass their own to
/// [`sign_create_with`]. P6-AS5: the mint's owner signature is made with
/// the same signer ([`sign_mint`]).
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

/// A3's refusals: the owner-key ones are S-R7 (P6-AS5: a mint whose owner
/// key is not ours or whose signature does not recover to the owner too),
/// the rest a draft mismatch (nothing is sent either way).
fn map_issue(e: IssueError) -> CoreError {
    match e {
        IssueError::OwnerKeyUnavailable
        | IssueError::OwnerMismatch
        | IssueError::OwnerKeyCheck
        | IssueError::NotAssetOwner
        | IssueError::MintSignature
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
/// the record already ran in the broadcaster. Never a retry. P6-AS5: a
/// mint's refusal becomes S-E2..S-E6 the same way. Either refusal is
/// marked `fee: false` (A4 review C4): an asset tx is never re-drafted at
/// Priority. Any other draft, or any other error, is `None` (unchanged).
pub(crate) fn after_broadcast(
    rt: &mut CoreRuntime,
    draft: DraftId,
    sent: &Result<rl_primitives::tx::Txid, CoreError>,
) -> Option<CoreError> {
    let d = rt.drafts.get(&draft).filter(|d| d.confirming)?;
    if let Some(m) = d.mint.as_ref() {
        return match sent {
            Err(CoreError::BroadcastRejected { reason, .. }) => {
                Some(CoreError::BroadcastRejected {
                    reason: mint_reject_sentence(&m.name, reason),
                    fee: false,
                })
            }
            _ => None,
        };
    }
    let op = d.issue.as_ref()?;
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
        Err(CoreError::BroadcastRejected { reason, .. }) => Some(CoreError::BroadcastRejected {
            reason: reject_sentence(&name, reason),
            fee: false,
        }),
        Err(_) => None,
    }
}

/// S-E6: anything the spec does not name, with the peer's text.
fn other_reject(reason: &str) -> String {
    format!("The network did not accept this. Nothing was spent. ({reason})")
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
        other_reject(reason)
    }
}

/// Spec 3.5, a mint: `bad-mint-assets-sig` S-E3 (a stale supply count),
/// `bad-max-mint-count` S-E4, `bad-assets-invalid-asset-id` S-E5 (the
/// create not in the peer's chain), the fee S-E2, anything else S-E6.
fn mint_reject_sentence(name: &str, reason: &str) -> String {
    if reason.contains("bad-mint-assets-sig") {
        S_E3.to_string()
    } else if reason.contains("bad-max-mint-count") {
        format!("All mints of {name} are already used. Nothing was spent.")
    } else if reason.contains("bad-assets-invalid-asset-id") {
        S_E5.to_string()
    } else if reason.contains("wrong-future-fee") {
        S_E2.to_string()
    } else {
        other_reject(reason)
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
            asset_mint: None,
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
            asset_mint: None,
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

    /// The miner fee of the mint fixture.
    const MINT_MINER: u64 = 1_000;

    /// The fixture's create, signed, then its first mint: one 150 RTM coin
    /// on receive index 0 (the owner), output 0 the asset output to the
    /// target, output 1 the change to receive index 1.
    fn mint_fixture() -> (Keychain, MintOp, Vec<SpendInput>, Vec<TxOut>, Vec<PrevOut>) {
        let (kc, op, inputs, outputs, prevouts) = fixture();
        let creating = sign_create_with(
            &op,
            &inputs,
            &outputs,
            &prevouts,
            Some(&kc),
            None,
            &test_sign,
        )
        .unwrap()
        .tx;
        let asset_id = rl_primitives::asset_tx::asset_id_for_txid(&creating.txid());
        let input = SpendInput {
            outpoint: OutPoint {
                txid: rl_primitives::hash::Hash256::of(b"mint coin"),
                vout: 1,
            },
            ..inputs[0].clone()
        };
        let change = TxOut {
            value: 150 * COIN - 100 * COIN - MINT_MINER,
            script: outputs[0].script.clone(),
        };
        let mint = MintOp {
            creating_tx: creating,
            asset_id: asset_id.clone(),
            name: "UNIT".into(),
            circulating_supply: 0,
            mints_confirmed: 0,
            fee: 100,
            owner: input.key_source,
            target_row: None,
        };
        let asset_out = mint_output(&op.payload, &asset_id).unwrap();
        let prevouts = vec![PrevOut {
            value: input.value,
            script: input.prev_script.clone(),
        }];
        (kc, mint, vec![input], vec![asset_out, change], prevouts)
    }

    fn sign_fixture_mint(signer: CompactSigner<'_>) -> Result<SignedTx, CoreError> {
        let (kc, op, inputs, outputs, prevouts) = mint_fixture();
        sign_mint_with(
            &op,
            &inputs,
            &outputs,
            &prevouts,
            &Params::REGTEST,
            Some(&kc),
            None,
            signer,
        )
    }

    fn is_mismatch(r: Result<(), CoreError>) -> bool {
        matches!(r, Err(CoreError::Other(ref m)) if m.starts_with(send::DRAFT_MISMATCH))
    }

    /// The product path: A2's wired signer signs the owner's mint signature
    /// and `verify_mint` passes it; the payload names the reviewed asset.
    #[test]
    fn the_wired_signer_signs_and_checks_a_mint() {
        let (_, op, ..) = mint_fixture();
        let signed = sign_fixture_mint(owner_check_signer()).unwrap();
        assert_eq!(
            (signed.tx.version, signed.tx.tx_type),
            (3, u16::from(TxType::MintAsset.to_u8()))
        );
        check_reviewed_mint(&signed.tx, 100 * COIN, Some(&op.asset_id)).unwrap();
    }

    /// A signature that does not recover to the owner key (a wrong signer)
    /// never leaves: S-R7.
    #[test]
    fn a_mint_signature_by_another_key_is_s_r7() {
        let e = sign_fixture_mint(&sign_other).unwrap_err();
        assert!(matches!(e, CoreError::Other(ref m) if m == S_R7), "{e:?}");
    }

    /// A mint draft has the asset output and the change; anything else is
    /// a draft mismatch before signing.
    #[test]
    fn a_mint_draft_of_another_shape_is_refused() {
        let (kc, op, inputs, outputs, prevouts) = mint_fixture();
        let e = sign_mint_with(
            &op,
            &inputs,
            &outputs[1..],
            &prevouts,
            &Params::REGTEST,
            Some(&kc),
            None,
            &test_sign,
        )
        .unwrap_err();
        assert!(is_mismatch(Err(e)));
    }

    #[test]
    fn a_signed_mint_matches_its_review_and_tampering_does_not() {
        let (_, op, ..) = mint_fixture();
        let tx = sign_fixture_mint(&test_sign).unwrap().tx;
        let id = Some(op.asset_id.as_str());
        check_reviewed_mint(&tx, 100 * COIN, id).unwrap();
        // The fee the draft showed differs; another asset; no asset.
        assert!(is_mismatch(check_reviewed_mint(&tx, 99 * COIN, id)));
        assert!(is_mismatch(check_reviewed_mint(
            &tx,
            100 * COIN,
            Some(&"cd".repeat(32))
        )));
        assert!(is_mismatch(check_reviewed_mint(&tx, 100 * COIN, None)));
        // A tx of another type or version.
        let mut create = tx.clone();
        create.tx_type = u16::from(TxType::NewAsset.to_u8());
        assert!(is_mismatch(check_reviewed_mint(&create, 100 * COIN, id)));
        let mut v2 = tx.clone();
        v2.version = 2;
        assert!(is_mismatch(check_reviewed_mint(&v2, 100 * COIN, id)));
        // Inputs the payload's hash does not cover.
        let mut moved = tx.clone();
        moved.inputs[0].prev_out.vout = 9;
        assert!(is_mismatch(check_reviewed_mint(&moved, 100 * COIN, id)));
        // Bytes behind the payload.
        let mut longer = tx;
        longer.extra_payload.push(0);
        assert!(is_mismatch(check_reviewed_mint(&longer, 100 * COIN, id)));
    }

    /// The confirm's last check binds a mint exactly (AS3 review L3):
    /// inputs − outputs = the reviewed miner fee + fee × COIN, the asset
    /// output and the change script as reviewed, the reviewed asset.
    #[test]
    fn check_against_draft_binds_a_mint_to_the_satoshi() {
        let (_, op, inputs, outputs, _) = mint_fixture();
        let tx = sign_fixture_mint(&test_sign).unwrap().tx;
        let spent = vec![(inputs[0].outpoint, inputs[0].value)];
        let reviewed = send::Reviewed {
            outputs: outputs
                .iter()
                .map(|o| (o.script.clone(), Some(o.value)))
                .collect(),
            miner_fee_sats: MINT_MINER,
            special_fee_sats: Some(100 * COIN),
            size_bytes: 600,
            change_outputs: vec![1],
            future_triggers: None,
            asset_create: None,
            asset_mint: Some(op.asset_id.clone()),
        };
        send::check_against_draft(&tx, &spent, &reviewed).unwrap();
        let off_by_one = send::Reviewed {
            miner_fee_sats: MINT_MINER + 1,
            ..reviewed.clone()
        };
        assert!(is_mismatch(send::check_against_draft(
            &tx,
            &spent,
            &off_by_one
        )));
        let mut other_change = reviewed.clone();
        other_change.outputs[1].0 = send::p2pkh_script(&Address::p2pkh(Hash160::of(b"x"))).unwrap();
        assert!(is_mismatch(send::check_against_draft(
            &tx,
            &spent,
            &other_change
        )));
        let other_asset = send::Reviewed {
            asset_mint: Some("cd".repeat(32)),
            ..reviewed.clone()
        };
        assert!(is_mismatch(send::check_against_draft(
            &tx,
            &spent,
            &other_asset
        )));
        // A plain draft's copy, or a create's: never a mint.
        let plain = send::Reviewed {
            special_fee_sats: None,
            asset_mint: None,
            ..reviewed.clone()
        };
        assert!(is_mismatch(send::check_against_draft(&tx, &spent, &plain)));
        let (_, create_op, ..) = fixture();
        let as_create = send::Reviewed {
            asset_create: Some(create_op.payload),
            asset_mint: None,
            ..reviewed
        };
        assert!(is_mismatch(send::check_against_draft(
            &tx, &spent, &as_create
        )));
    }

    #[test]
    fn mint_rejects_become_the_spec_sentences() {
        assert_eq!(
            mint_reject_sentence("GOLD", "tx: bad-mint-assets-sig"),
            S_E3
        );
        assert_eq!(
            mint_reject_sentence("GOLD", "tx: bad-max-mint-count"),
            "All mints of GOLD are already used. Nothing was spent."
        );
        assert_eq!(
            mint_reject_sentence("GOLD", "tx: bad-assets-invalid-asset-id"),
            S_E5
        );
        assert_eq!(
            mint_reject_sentence("GOLD", "bad-txns-wrong-future-fee-or-not-enable"),
            S_E2
        );
        assert_eq!(
            mint_reject_sentence("GOLD", "bad-txns-inputs-missingorspent"),
            "The network did not accept this. Nothing was spent. (bad-txns-inputs-missingorspent)"
        );
    }

    #[test]
    fn only_plain_roots_are_mintable() {
        let (_, op, ..) = fixture();
        let p = op.payload;
        assert!(mintable_kind(&p));
        assert!(!mintable_kind(&NewAssetTx {
            is_unique: true,
            ..p.clone()
        }));
        assert!(!mintable_kind(&NewAssetTx {
            distribution_type: 1,
            ..p.clone()
        }));
        assert!(!mintable_kind(&NewAssetTx { amount: 0, ..p }));
        assert_eq!(all_used(3), "All 3 mints are used.");
    }
}
