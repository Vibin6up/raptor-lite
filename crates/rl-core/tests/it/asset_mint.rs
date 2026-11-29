//! P6-AS5 (asset-create spec, card A5): `Core::owned_assets`,
//! `Core::draft_asset_mint` and the mint's confirm, without a network.
//!
//! A create reaches the wallet's ledger two ways here: the product path
//! (A4's draft and confirm through a recording stand-in broadcaster, then
//! the block written into the wallet DB as the sync would write it) and a
//! crafted type-8 tx written as mined (a create of any origin: a foreign
//! owner, an imported key's). Mints are crafted the same way. A mint is
//! refused until the wallet is synced (spec R2); the tests publish that
//! state with `Core::test_publish_sync`. A regtest mint is A6's job.
//!
//! Every refusal is a spec sentence (section 4) or one of A5's three
//! (not owned, still syncing, mints changed). A4's helpers and its module
//! lock are shared (`crate::asset_create`): `Core` keeps one process-wide
//! runtime slot, so every test takes the lock and stops its core.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rl_core::api::{
    AssetMintDraft, Core, CoreError, RestoreSource, RestoreWallet, SecretString, SyncPhase,
};
use rl_core::spv::ScanState;
use rl_core::{Address, Params, RecordingBroadcaster};
use rl_primitives::asset_tx::{MintAssetTx, NewAssetTx, asset_id_for_txid};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid, inputs_hash};
use rl_wallet::builder::asset_issue::mint_output;
use rl_wallet::keys::{Keychain, Mnemonic};
use rl_wallet::ledger::{Ledger, LedgerEvent};
use rusqlite::Connection;

use crate::asset_create::{
    Answer, COIN, PASSWORD, S_R1, S_R2, S_R4, S_R6, SPORK_100, SPORK_101, SPORK_ASSET_ZERO,
    SPORK_OFF, foreign, fresh_dir, fund, hd_wallet, lock, request, seed_spork22, start_core,
};
use crate::core_guard::CoreOnly;

pub(crate) const NOT_OWNED: &str = "This wallet doesn't own this asset, so it can't mint it.";
pub(crate) const WAITING_FIRST_BLOCK: &str = "Waiting for the asset's first block.";
pub(crate) const MINT_PENDING: &str = "A mint is waiting for a block.";
pub(crate) const NOT_SYNCED: &str =
    "The wallet is still syncing. Wait for sync to finish, then mint.";
const MINT_CHANGED: &str =
    "The asset's mints changed while you were reviewing. Nothing was sent. Review again.";
const S_E3: &str = "The network did not accept the mint. Nothing was spent. Let the wallet finish syncing, then try again.";
const S_E5: &str = "The network doesn't have this asset in a block yet. Nothing was spent. Try again after the next block.";

pub(crate) fn pw() -> SecretString {
    SecretString::new(PASSWORD.to_string())
}

pub(crate) fn h160(a: &Address) -> Hash160 {
    match a {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    }
}

pub(crate) fn p2pkh(h: Hash160) -> Vec<u8> {
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h.as_bytes());
    script.extend_from_slice(&[0x88, 0xac]);
    script
}

/// A plain root payload as this wallet's create writes it: 1,000 units
/// per mint, 2 decimals, fee 100.
pub(crate) fn payload(name: &str, owner: Hash160, target: Hash160, max_mints: u16) -> NewAssetTx {
    NewAssetTx {
        version: 1,
        name: name.to_string(),
        updatable: false,
        is_unique: false,
        max_mint_count: max_mints,
        decimal_point: 2,
        reference_hash: String::new(),
        fee: 100,
        distribution_type: 0,
        target_address: target,
        issue_frequency: 0,
        amount: 1_000 * COIN as i64,
        owner_address: owner,
        collateral_address: Hash160::ZERO,
        sub_asset: None,
        ex_chain_type: 0,
        external_payout_script: vec![],
        external_txid: Txid::ZERO,
        external_confirmations: 0,
        inputs_hash: Hash256::ZERO,
    }
}

/// A version-3 special tx of `tx_type` paying `to` one RTM from a coin no
/// wallet here knows (`n` keeps the txids apart).
pub(crate) fn special(tx_type: u16, extra_payload: Vec<u8>, to: Hash160, n: u32) -> RawTx {
    RawTx {
        version: 3,
        tx_type,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::of(b"an outside coin"),
                vout: n,
            },
            script_sig: vec![],
            sequence: 0xFFFF_FFFF,
        }],
        outputs: vec![TxOut {
            value: COIN,
            script: p2pkh(to),
        }],
        nlocktime: 0,
        extra_payload,
    }
}

/// A create of any origin (it pays this wallet, so the ledger keeps it)
/// and its asset id.
pub(crate) fn crafted_create(p: &NewAssetTx, to: Hash160, n: u32) -> (RawTx, String) {
    let mut tx = special(8, vec![], to, n);
    let p = NewAssetTx {
        inputs_hash: inputs_hash(&tx.inputs),
        ..p.clone()
    };
    tx.extra_payload = p.to_payload();
    let id = asset_id_for_txid(&tx.txid());
    (tx, id)
}

/// A mint of `asset_id` of any origin with a signature nobody made. In a
/// block it still counts (the block is the proof); outside one it is
/// nothing (P6-AS6, A5 review C1).
pub(crate) fn crafted_mint(asset_id: &str, to: Hash160, n: u32) -> RawTx {
    let mut tx = special(10, vec![], to, n);
    tx.extra_payload = MintAssetTx {
        version: 1,
        asset_id: asset_id.to_string(),
        fee: 100,
        inputs_hash: inputs_hash(&tx.inputs),
        sig: vec![0; 65],
    }
    .to_payload();
    tx
}

pub(crate) fn wallet_path(dir: &Path) -> PathBuf {
    dir.join("regtest").join("wallets").join("w.sqlite")
}

/// Write `txs` as mined at `height` and move the tip there, as the sync
/// would.
pub(crate) fn mine(dir: &Path, txs: &[&RawTx], height: u64) {
    let mut ledger = Ledger::open(wallet_path(dir), Params::REGTEST).unwrap();
    for tx in txs {
        ledger
            .apply(&LedgerEvent::Mined {
                tx: (*tx).clone(),
                height,
                block_hash: Hash256::of(format!("block-{height}").as_bytes()),
            })
            .unwrap();
    }
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .unwrap();
}

/// Write `tx` as seen in the mempool (not in a block) by two peers.
fn seen(dir: &Path, tx: &RawTx) {
    seen_by(dir, tx, 2);
}

/// Write `tx` as seen in the mempool by `peers` peers (1: one peer's word,
/// status Unverified).
pub(crate) fn seen_by(dir: &Path, tx: &RawTx, peers: u32) {
    let mut ledger = Ledger::open(wallet_path(dir), Params::REGTEST).unwrap();
    ledger
        .apply(&LedgerEvent::SeenUnconfirmed {
            tx: tx.clone(),
            peers,
        })
        .unwrap();
}

/// A plain (version 1) payment of `out` from a coin no wallet here knows.
fn payment(out: TxOut, n: u32) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::of(b"an outside coin"),
                vout: n,
            },
            script_sig: vec![],
            sequence: 0xFFFF_FFFF,
        }],
        outputs: vec![out],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// Synced as the live sync reports it: steady state at `height` and the
/// scan settled at the tip (P6-AS6, A5 review C2: a mint needs both).
pub(crate) async fn synced(core: &Core, height: u32) {
    core.test_publish_sync(SyncPhase::SteadyState, height).await;
    core.test_set_scan_state(ScanState::Settled);
}

/// Wire a recording stand-in that answers `reject` (or the txid).
pub(crate) fn wire(reject: Option<&str>) -> Arc<Answer> {
    let answer = Arc::new(Answer::new(reject));
    rl_core::set_broadcaster(Arc::new(RecordingBroadcaster::new(answer.clone())))
        .unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
    answer
}

pub(crate) fn refusal(r: Result<AssetMintDraft, CoreError>) -> String {
    match r {
        Err(CoreError::Other(m)) => m,
        other => panic!("expected a refusal sentence, got {other:?}"),
    }
}

pub(crate) fn confirm_refusal(r: Result<Txid, CoreError>) -> String {
    match r {
        Err(CoreError::Other(m)) => m,
        other => panic!("expected a refusal sentence, got {other:?}"),
    }
}

/// The `asset_meta` row's source for `id`, if any.
fn meta_source(dir: &Path, id: &str) -> Option<String> {
    let conn = Connection::open(wallet_path(dir)).unwrap();
    conn.query_row(
        "SELECT source FROM asset_meta WHERE asset_id = ?1",
        [id],
        |r| r.get(0),
    )
    .ok()
}

/// An HD wallet with 500 RTM, spork 22 at 100 RTM, and a crafted create
/// of `name` owned by its first address (target the same) in a block at
/// height 6, synced. Returns the core, its dir, the owner hash and the id.
pub(crate) async fn crafted_wallet(
    tag: &str,
    name: &str,
    max_mints: u16,
) -> (CoreOnly, PathBuf, Hash160, String) {
    let (core, dir) = hd_wallet(tag).await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let me = h160(&addr);
    let (create, id) = crafted_create(&payload(name, me, me, max_mints), me, 1);
    mine(&dir, &[&create], 6);
    synced(&core, 6).await;
    (core, dir, me, id)
}

/// Spec 3.3/3.4 on the product path: A4's create, once in a block, is
/// owned and its metadata row is written as verified; the mint draft
/// matches the review to the satoshi; the confirm broadcasts that mint;
/// the mint then waits for its block (no second mint meanwhile); the mined
/// mint counts and the next one is number 2.
#[tokio::test]
async fn own_create_mints_and_counts_on_the_product_path() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("product").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let answer = wire(None);
    let c = core.draft_asset_create(request("MINTME")).await.unwrap();
    core.confirm(c.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("create confirm: {e}"));
    let create = answer.last().expect("the create was broadcast");
    let id = asset_id_for_txid(&create.txid());
    assert_eq!(
        meta_source(&dir, &id),
        None,
        "no verified row before a block"
    );
    mine(&dir, &[&create], 6);
    synced(&core, 6).await;

    let owned = core.owned_assets().await.unwrap();
    assert_eq!(owned.len(), 1, "{owned:?}");
    let a = &owned[0];
    assert_eq!(a.asset_id, id);
    assert_eq!(
        (a.name.as_str(), a.decimals, a.amount_per_mint, a.max_mints),
        ("MINTME", 2, 1_000, 10)
    );
    assert_eq!(
        (a.mints_confirmed, a.mint_pending, a.created_confirmed),
        (0, false, true)
    );
    assert_eq!((&a.owner, &a.target), (&c.owner, &c.owner));
    assert_eq!(
        meta_source(&dir, &id).as_deref(),
        Some("verified"),
        "spec 3.4: a create in a block proves its metadata"
    );

    // A pasted id in upper case finds the asset.
    let d = core
        .draft_asset_mint(&id.to_ascii_uppercase())
        .await
        .unwrap_or_else(|e| panic!("mint draft: {e}"));
    assert_eq!(
        (d.asset_id.as_str(), d.name.as_str()),
        (id.as_str(), "MINTME")
    );
    assert_eq!(
        (
            d.decimals,
            d.amount_per_mint,
            d.mint_number,
            d.max_mints,
            d.fee_rtm
        ),
        (2, 1_000, 1, 10, 100)
    );
    assert_eq!((&d.owner, &d.target), (&c.owner, &c.owner));
    assert!(!d.owner_imported);
    assert!(d.target_in_wallet);
    assert_eq!(d.owner_label.as_deref(), Some("Owner of MINTME"));
    let dr = &d.draft;
    assert_eq!(dr.special_fee_sats, Some(100 * COIN));
    assert_eq!(dr.outputs.len(), 2, "the asset output and the change");
    assert_eq!(dr.change_index, Some(1));
    let asset_out = &dr.outputs[0];
    assert_eq!(asset_out.value_sats, Some(0));
    assert_eq!(asset_out.address.as_ref(), Some(&d.target));
    let t = asset_out
        .asset
        .as_ref()
        .expect("the asset output names the asset");
    assert_eq!(
        (t.asset_id.as_str(), t.amount, t.is_unique),
        (id.as_str(), 1_000 * COIN as i64, false)
    );
    let inputs: u64 = dr.inputs.iter().map(|i| i.value_sats.unwrap()).sum();
    let outputs: u64 = dr.outputs.iter().map(|o| o.value_sats.unwrap()).sum();
    assert_eq!(
        inputs - outputs,
        dr.miner_fee_sats + 100 * COIN,
        "inputs − outputs = miner fee + special fee"
    );
    assert!(dr.miner_fee_sats > 0);
    assert!(dr.outputs[1].value_sats.unwrap() >= 546);

    core.confirm(dr.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    let tx = answer.last().expect("the mint was broadcast");
    assert_eq!((tx.version, tx.tx_type), (3, 10));
    let p = MintAssetTx::from_payload(&tx.extra_payload).unwrap();
    assert_eq!(
        (p.version, p.asset_id.as_str(), p.fee),
        (1, id.as_str(), 100)
    );
    assert_eq!(tx.outputs.len(), 2);
    for (o, v) in tx.outputs.iter().zip(&dr.outputs) {
        assert_eq!((Some(o.value), &o.script), (v.value_sats, &v.script));
    }
    let sent: u64 = tx.outputs.iter().map(|o| o.value).sum();
    assert_eq!(inputs - sent, dr.miner_fee_sats + 100 * COIN);

    // Recorded as an own send, the mint waits for its block.
    let a = &core.owned_assets().await.unwrap()[0];
    assert_eq!((a.mints_confirmed, a.mint_pending), (0, true));
    assert_eq!(refusal(core.draft_asset_mint(&id).await), MINT_PENDING);

    mine(&dir, &[&tx], 7);
    synced(&core, 7).await;
    let a = &core.owned_assets().await.unwrap()[0];
    assert_eq!((a.mints_confirmed, a.mint_pending), (1, false));
    let d2 = core.draft_asset_mint(&id).await.unwrap();
    assert_eq!(d2.mint_number, 2);
    core.stop();
}

/// Owned = this wallet signs with the owner key. A create in a block whose
/// owner is ours counts whatever its origin; a foreign owner's create
/// (even one that pays this wallet) does not; a create the network refused
/// leaves no row; an own create not yet in a block is listed as waiting
/// and refuses to mint. A mint to an outside target is outside the wallet.
#[tokio::test]
async fn owned_assets_are_the_creates_this_wallet_signs_for() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("owned").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    fund(&dir, &addr, 500 * COIN, 1);
    let me = h160(&addr);
    let outside = h160(&foreign());
    let (mine_tx, mine_id) = crafted_create(&payload("CRAFTED", me, outside, 3), me, 1);
    let (theirs_tx, theirs_id) = crafted_create(&payload("THEIRS", outside, me, 3), me, 2);
    mine(&dir, &[&mine_tx, &theirs_tx], 6);
    synced(&core, 6).await;

    let refused = wire(Some("tx: bad-assets-name"));
    let r = core.draft_asset_create(request("REFUSED")).await.unwrap();
    assert!(core.confirm(r.draft.id, pw()).await.is_err());
    assert_eq!(refused.calls.load(Ordering::SeqCst), 1);
    let accepted = wire(None);
    let w = core.draft_asset_create(request("WAITING")).await.unwrap();
    core.confirm(w.draft.id, pw()).await.unwrap();
    let waiting_id = asset_id_for_txid(&accepted.last().unwrap().txid());

    let owned = core.owned_assets().await.unwrap();
    let listed: Vec<_> = owned
        .iter()
        .map(|a| (a.name.as_str(), a.created_confirmed))
        .collect();
    assert_eq!(listed, vec![("CRAFTED", true), ("WAITING", false)]);
    assert_eq!(owned[0].asset_id, mine_id);
    assert_eq!(owned[0].target, foreign());
    assert_eq!(owned[1].asset_id, waiting_id);
    assert_eq!(
        refusal(core.draft_asset_mint(&waiting_id).await),
        WAITING_FIRST_BLOCK
    );
    assert_eq!(refusal(core.draft_asset_mint(&theirs_id).await), NOT_OWNED);
    assert_eq!(
        refusal(core.draft_asset_mint(&"ab".repeat(32)).await),
        NOT_OWNED
    );
    assert_eq!(refusal(core.draft_asset_mint("not an id").await), NOT_OWNED);

    let d = core.draft_asset_mint(&mine_id).await.unwrap();
    assert_eq!(d.target, foreign());
    assert!(!d.target_in_wallet);
    assert!(
        !d.draft.outputs[0].is_ours,
        "the minted units leave the wallet"
    );
    assert!(d.draft.outputs[1].is_ours, "the change stays");
    core.stop();
}

/// Mints count from the ledger: in a block = confirmed (any origin and any
/// target: Core counts every mint), an unsigned one outside a block is
/// nothing; a mint of another asset counts for that asset only; all used
/// refuses.
#[tokio::test]
async fn mints_count_when_in_a_block_and_naming_the_asset() {
    let _lock = lock().await;
    let (core, dir, me, id) = crafted_wallet("counts", "COUNTED", 2).await;
    let (other, other_id) = crafted_create(&payload("OTHER", me, me, 2), me, 2);
    mine(&dir, &[&other], 6);
    let outside = h160(&foreign());
    // A mint of each in a block (COUNTED's to an outside target, paying its
    // change here), and a second mint of COUNTED only seen.
    let mut to_outside = crafted_mint(&id, me, 3);
    to_outside.outputs.insert(
        0,
        TxOut {
            value: 0,
            script: p2pkh(outside),
        },
    );
    mine(&dir, &[&to_outside, &crafted_mint(&other_id, me, 4)], 7);
    let unmined = crafted_mint(&id, me, 5);
    seen(&dir, &unmined);
    synced(&core, 7).await;

    let owned = core.owned_assets().await.unwrap();
    let of = |want: &str| {
        let a = owned.iter().find(|a| a.asset_id == want).unwrap();
        (a.mints_confirmed, a.mint_pending)
    };
    assert_eq!(of(&id), (1, false));
    assert_eq!(of(&other_id), (1, false));
    assert_eq!(core.draft_asset_mint(&id).await.unwrap().mint_number, 2);
    assert_eq!(
        core.draft_asset_mint(&other_id).await.unwrap().mint_number,
        2
    );

    mine(&dir, &[&unmined], 8);
    synced(&core, 8).await;
    let owned = core.owned_assets().await.unwrap();
    let a = owned.iter().find(|a| a.asset_id == id).unwrap();
    assert_eq!((a.mints_confirmed, a.mint_pending), (2, false));
    assert_eq!(
        refusal(core.draft_asset_mint(&id).await),
        "All 2 mints are used."
    );
    core.stop();
}

/// A5 review C1: anyone can relay a type-10 transaction naming our asset
/// (the id is public) that pays a little to this wallet. One the owner
/// did not sign never blocks our minting, however many peers show it. Our
/// own unconfirmed mint does, and so does one the owner key signed
/// somewhere else (the same wallet on another machine).
#[tokio::test]
async fn only_a_mint_the_owner_signed_is_pending() {
    let _lock = lock().await;
    let (core, dir, me, id) = crafted_wallet("c1", "SQUATTED", 5).await;

    seen_by(&dir, &crafted_mint(&id, me, 3), 1);
    seen_by(&dir, &crafted_mint(&id, me, 4), 2);
    let a = &core.owned_assets().await.unwrap()[0];
    assert_eq!(
        (a.mints_confirmed, a.mint_pending),
        (0, false),
        "a mint the owner did not sign is not ours to wait for"
    );
    let answer = wire(None);
    let d = core
        .draft_asset_mint(&id)
        .await
        .unwrap_or_else(|e| panic!("mint draft with a forged mint around: {e}"));
    assert_eq!(d.mint_number, 1);
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    let ours = answer.last().expect("the mint was broadcast");

    // Our own mint is pending.
    let a = &core.owned_assets().await.unwrap()[0];
    assert_eq!((a.mints_confirmed, a.mint_pending), (0, true));
    assert_eq!(refusal(core.draft_asset_mint(&id).await), MINT_PENDING);

    // The same mint as another copy of this wallet sees it: not recorded
    // as ours, still signed by the owner at the current supply.
    let conn = Connection::open(wallet_path(&dir)).unwrap();
    let n = conn
        .execute(
            "UPDATE transactions SET is_own = 0 WHERE txid = ?1",
            [ours.txid().as_bytes().to_vec()],
        )
        .unwrap();
    assert_eq!(n, 1, "the mint row");
    drop(conn);
    let a = &core.owned_assets().await.unwrap()[0];
    assert_eq!((a.mints_confirmed, a.mint_pending), (0, true));
    assert_eq!(refusal(core.draft_asset_mint(&id).await), MINT_PENDING);

    // A mint that landed in a block first moves the supply: the signature
    // above no longer matches it (Core refuses it too), so the next mint
    // is allowed.
    mine(&dir, &[&crafted_mint(&id, me, 3)], 7);
    synced(&core, 7).await;
    let a = &core.owned_assets().await.unwrap()[0];
    assert_eq!((a.mints_confirmed, a.mint_pending), (1, false));
    assert_eq!(core.draft_asset_mint(&id).await.unwrap().mint_number, 2);
    core.stop();
}

/// A5 review C2: following the tip is not enough. While the scan still
/// catches up (blocks after a restart), a mint count can be short, so a
/// mint waits for the scan to settle, at the draft and at the confirm.
#[tokio::test]
async fn mint_waits_for_the_scan_to_settle() {
    let _lock = lock().await;
    let (core, _dir, _me, id) = crafted_wallet("c2", "SCANNED", 5).await;
    let answer = wire(None);
    for state in [ScanState::Initial, ScanState::Recheck, ScanState::CatchUp] {
        core.test_set_scan_state(state);
        assert_eq!(
            refusal(core.draft_asset_mint(&id).await),
            NOT_SYNCED,
            "{state:?}"
        );
    }
    core.test_set_scan_state(ScanState::Settled);
    let d = core.draft_asset_mint(&id).await.unwrap();
    core.test_set_scan_state(ScanState::CatchUp);
    assert_eq!(
        confirm_refusal(core.confirm(d.draft.id, pw()).await),
        NOT_SYNCED
    );
    assert_eq!(answer.calls.load(Ordering::SeqCst), 0, "nothing was sent");
    core.test_set_scan_state(ScanState::Settled);
    let d = core.draft_asset_mint(&id).await.unwrap();
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    core.stop();
}

/// A mint is paid in plain RTM only. A coin carrying an asset (here with
/// RTM on it) never pays the fee: with too little plain RTM the draft
/// refuses (S-R5), and with enough it leaves the asset coin alone.
#[tokio::test]
async fn a_mint_never_spends_an_asset_coin() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("assetcoin").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 50 * COIN, 0);
    let me = h160(&addr);
    let p = payload("HOLDER", me, me, 5);
    let (create, id) = crafted_create(&p, me, 1);
    let units = TxOut {
        value: 1_000 * COIN,
        ..mint_output(&p, &id).unwrap()
    };
    mine(&dir, &[&create, &payment(units, 2)], 6);
    synced(&core, 6).await;
    assert_eq!(
        refusal(core.draft_asset_mint(&id).await),
        "Not enough RTM. You need 100 RTM for the fee."
    );

    fund(&dir, &addr, 200 * COIN, 1);
    synced(&core, 6).await;
    let d = core.draft_asset_mint(&id).await.unwrap();
    assert!(!d.draft.inputs.is_empty());
    for i in &d.draft.inputs {
        assert!(i.asset.is_none(), "an asset coin pays for nothing: {i:?}");
    }
    let spent: u64 = d.draft.inputs.iter().map(|i| i.value_sats.unwrap()).sum();
    assert!(spent <= 251 * COIN, "{spent}");
    core.stop();
}

/// Before the coins: not synced (Core starts idle; a sync that is not
/// following the tip), then the fee gate (S-R1 no row, S-R2 switched off
/// or an asset byte of 0).
#[tokio::test]
async fn mint_waits_for_sync_and_the_fee() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("gate").await;
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let me = h160(&addr);
    let (create, id) = crafted_create(&payload("GATED", me, me, 5), me, 1);
    mine(&dir, &[&create], 6);
    assert_eq!(refusal(core.draft_asset_mint(&id).await), NOT_SYNCED);
    core.test_publish_sync(SyncPhase::Headers, 6).await;
    assert_eq!(refusal(core.draft_asset_mint(&id).await), NOT_SYNCED);
    synced(&core, 6).await;
    assert_eq!(refusal(core.draft_asset_mint(&id).await), S_R1);
    seed_spork22(&dir, None);
    assert_eq!(refusal(core.draft_asset_mint(&id).await), S_R1);
    seed_spork22(&dir, Some(SPORK_OFF));
    assert_eq!(refusal(core.draft_asset_mint(&id).await), S_R2);
    seed_spork22(&dir, Some(SPORK_ASSET_ZERO));
    assert_eq!(refusal(core.draft_asset_mint(&id).await), S_R2);
    seed_spork22(&dir, Some(SPORK_100));
    assert_eq!(core.draft_asset_mint(&id).await.unwrap().fee_rtm, 100);
    core.stop();
}

/// S-R6: a watch-only wallet owns nothing (it signs nothing) and refuses
/// to mint before anything else.
#[tokio::test]
async fn watch_only_wallet_owns_nothing_and_cannot_mint() {
    let _lock = lock().await;
    let dir = fresh_dir("mint-watch");
    let core = start_core(&dir);
    let m = Mnemonic::from_words(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    )
    .unwrap();
    let xpub = Keychain::from_mnemonic(&m, "", &Params::REGTEST)
        .unwrap()
        .xpub_for_account(0)
        .unwrap()
        .to_string();
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: pw(),
        source: RestoreSource::Xpub(xpub),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
    let core = CoreOnly::new(core);
    let addr = core.receive_address(None).await;
    let me = h160(&addr);
    let (create, id) = crafted_create(&payload("WATCHED", me, me, 5), me, 1);
    mine(&dir, &[&create], 6);
    synced(&core, 6).await;
    assert!(core.owned_assets().await.unwrap().is_empty());
    assert_eq!(refusal(core.draft_asset_mint(&id).await), S_R6);
    core.stop();
}

/// The confirm reads everything again: a fee that moved (S-R4), a sync
/// that fell behind, or a mint that landed during the review (the supply
/// count the owner would sign is stale) refuses before anything is signed
/// or sent, and the draft is gone. Reviewed again, the mint goes out.
#[tokio::test]
async fn confirm_refuses_a_moved_fee_sync_or_count() {
    let _lock = lock().await;
    let (core, dir, me, id) = crafted_wallet("stale", "STALE", 5).await;
    let answer = wire(None);

    let d = core.draft_asset_mint(&id).await.unwrap();
    seed_spork22(&dir, Some(SPORK_101));
    assert_eq!(confirm_refusal(core.confirm(d.draft.id, pw()).await), S_R4);
    assert!(matches!(
        core.confirm(d.draft.id, pw()).await,
        Err(CoreError::UnknownDraft)
    ));
    seed_spork22(&dir, Some(SPORK_100));

    let d = core.draft_asset_mint(&id).await.unwrap();
    core.test_publish_sync(SyncPhase::Headers, 6).await;
    assert_eq!(
        confirm_refusal(core.confirm(d.draft.id, pw()).await),
        NOT_SYNCED
    );
    synced(&core, 6).await;

    let d = core.draft_asset_mint(&id).await.unwrap();
    assert_eq!(d.mint_number, 1);
    mine(&dir, &[&crafted_mint(&id, me, 2)], 7);
    synced(&core, 7).await;
    assert_eq!(
        confirm_refusal(core.confirm(d.draft.id, pw()).await),
        MINT_CHANGED
    );
    assert_eq!(answer.calls.load(Ordering::SeqCst), 0, "nothing was sent");

    let d = core.draft_asset_mint(&id).await.unwrap();
    assert_eq!(d.mint_number, 2);
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    assert_eq!(answer.calls.load(Ordering::SeqCst), 1);
    core.stop();
}

/// A peer's refusal of a mint is the spec's sentence (S-E3 signature,
/// S-E4 all used, S-E5 no create in a block on its chain, S-E6 anything
/// else), never retried; the recorded send is undone, so no mint is
/// pending and the coins are free for the next draft.
#[tokio::test]
async fn mint_rejects_are_the_spec_sentences_and_free_the_coins() {
    let _lock = lock().await;
    let (core, _dir, _me, id) = crafted_wallet("rejects", "REFUSED", 5).await;
    let cases = [
        ("tx: bad-mint-assets-sig", S_E3.to_string()),
        (
            "tx: bad-max-mint-count",
            "All mints of REFUSED are already used. Nothing was spent.".to_string(),
        ),
        ("tx: bad-assets-invalid-asset-id", S_E5.to_string()),
        (
            "tx: bad-txns-inputs-missingorspent",
            "The network did not accept this. Nothing was spent. (tx: bad-txns-inputs-missingorspent)"
                .to_string(),
        ),
    ];
    for (reason, want) in cases {
        let answer = wire(Some(reason));
        let d = core
            .draft_asset_mint(&id)
            .await
            .unwrap_or_else(|e| panic!("{reason}: draft {e}"));
        let e = core.confirm(d.draft.id, pw()).await.unwrap_err();
        assert!(
            matches!(e, CoreError::BroadcastRejected { ref reason, fee: false } if *reason == want),
            "{e:?}"
        );
        assert_eq!(answer.calls.load(Ordering::SeqCst), 1, "no retry");
        let a = &core.owned_assets().await.unwrap()[0];
        assert_eq!(
            (a.mints_confirmed, a.mint_pending),
            (0, false),
            "{reason}: the recorded mint is undone"
        );
    }
    core.stop();
}

/// The no-password confirm mints too (the unlock opened the spending
/// window).
#[tokio::test]
async fn confirm_unlocked_mints() {
    let _lock = lock().await;
    let (core, _dir, _me, id) = crafted_wallet("unlocked", "NOPASS", 5).await;
    let answer = wire(None);
    let d = core.draft_asset_mint(&id).await.unwrap();
    core.confirm_unlocked(d.draft.id)
        .await
        .unwrap_or_else(|e| panic!("confirm_unlocked: {e}"));
    let tx = answer.last().expect("the mint was broadcast");
    assert_eq!(tx.tx_type, 10);
    assert_eq!(
        MintAssetTx::from_payload(&tx.extra_payload)
            .unwrap()
            .asset_id,
        id
    );
    core.stop();
}

/// An imported key can own and mint (Q5), compressed or not: listed as
/// owned, the draft says the owner is imported, the change goes back to
/// the imported address, and the confirm signs the owner signature with
/// that key (`verify_mint` checks it before the broadcast).
#[tokio::test]
async fn imported_key_owner_mints() {
    let _lock = lock().await;
    for (byte, compressed) in [(0x42u8, true), (0x43, false)] {
        let dir = fresh_dir(if compressed {
            "mint-imp-c"
        } else {
            "mint-imp-u"
        });
        let core = start_core(&dir);
        let wif = rl_primitives::address::wif_encode(&[byte; 32], compressed, &Params::REGTEST);
        core.restore_wallet(RestoreWallet {
            name: "w".into(),
            password: pw(),
            source: RestoreSource::Wif(wif),
            birthday: None,
        })
        .await
        .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
        let core = CoreOnly::new(core);
        core.unlock(pw())
            .await
            .unwrap_or_else(|e| panic!("unlock: {e}"));
        seed_spork22(&dir, Some(SPORK_100));
        let addr = core.receive_address(None).await;
        fund(&dir, &addr, 500 * COIN, 0);
        let me = h160(&addr);
        let (create, id) = crafted_create(&payload("IMPORTED", me, me, 5), me, 1);
        mine(&dir, &[&create], 6);
        synced(&core, 6).await;
        assert_eq!(
            core.owned_assets().await.unwrap().len(),
            1,
            "compressed {compressed}"
        );
        // P6-X77-f1: an imported key's first scan has not counted every
        // mint yet, whatever the live line reads.
        let e = core.draft_asset_mint(&id).await.unwrap_err();
        assert_eq!(
            e.to_string(),
            "The wallet is still syncing. You can mint once it is synced."
        );
        rl_store::WalletDb::open(wallet_path(&dir))
            .unwrap()
            .settings_set("first_scan_pending", "0")
            .unwrap();
        let answer = wire(None);
        let d = core.draft_asset_mint(&id).await.unwrap();
        assert!(d.owner_imported);
        assert_eq!(d.owner, addr);
        assert_eq!(d.draft.outputs[1].address.as_ref(), Some(&addr));
        core.confirm(d.draft.id, pw())
            .await
            .unwrap_or_else(|e| panic!("compressed {compressed}: confirm {e}"));
        assert_eq!(answer.last().unwrap().tx_type, 10);
        core.stop();
    }
}

/// A create row whose stored bytes do not hash to its txid is skipped
/// (spec 3.3 step 2): not listed, not mintable.
#[tokio::test]
async fn a_create_row_that_does_not_hash_to_its_id_is_skipped() {
    let _lock = lock().await;
    let (core, dir, _me, id) = crafted_wallet("tamper", "TAMPERED", 5).await;
    assert_eq!(core.owned_assets().await.unwrap().len(), 1);
    let conn = Connection::open(wallet_path(&dir)).unwrap();
    let (rowid, mut raw): (i64, Vec<u8>) = conn
        .query_row(
            "SELECT rowid, raw FROM transactions WHERE substr(raw, 1, 4) = X'03000800'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // The payload's last byte: it still decodes, it no longer hashes.
    *raw.last_mut().unwrap() ^= 1;
    conn.execute(
        "UPDATE transactions SET raw = ?1 WHERE rowid = ?2",
        rusqlite::params![raw, rowid],
    )
    .unwrap();
    assert!(core.owned_assets().await.unwrap().is_empty());
    assert_eq!(refusal(core.draft_asset_mint(&id).await), NOT_OWNED);
    core.stop();
}
