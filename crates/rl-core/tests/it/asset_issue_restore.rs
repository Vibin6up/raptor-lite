//! P6-AS7 (asset-create spec, card A7): what a restore, a reorg and the
//! full-block catch-up leave behind for `Core::owned_assets` and
//! `Core::draft_asset_mint`, without a network.
//!
//! Creates and mints (types 8 and 10) are not in filtered blocks, so after
//! a restore they come only from the full-block catch-up. Each test here
//! lets that path (`SpvRuntime::plan_hidden_catchup` and
//! `apply_hidden_catchup`, over a small stored chain) book them into the
//! wallet the Core has open, then reads the Core. The regtest proof with
//! Raptoreum Core as the judge is in `rl-cli/tests/e2e_asset_issue.rs`.
//!
//! A4's and A5's helpers and their module lock are shared
//! (`crate::asset_create`, `crate::asset_mint`).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rl_core::api::{Core, Event, OwnedAsset};
use rl_core::spv::{SpvEvent, SpvRuntime};
use rl_core::{Chain, Params};
use rl_primitives::block::Block;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{RawTx, TxOut};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::{Ledger, LedgerEvent};
use rusqlite::Connection;
use tokio::sync::broadcast;

use crate::asset_create::{COIN, SPORK_100, foreign, fund, hd_wallet, lock, request, seed_spork22};
use crate::asset_mint::{
    MINT_PENDING, NOT_OWNED, NOT_SYNCED, WAITING_FIRST_BLOCK, confirm_refusal, crafted_create,
    crafted_mint, crafted_wallet, h160, mine, p2pkh, payload, pw, refusal, seen_by, special,
    synced, wallet_path, wire,
};
use crate::hidden_catchup::{Side, make_chain, tip};

const T0: u32 = 1_614_369_600;

/// The sync's runtime on the open wallet's ledger, watching `me`, over a
/// stored chain whose blocks 1.. hold `blocks` (block 0 is empty); this
/// session's scan range is all of them.
struct Session {
    spv: SpvRuntime,
    hashes: Vec<Hash256>,
    blocks: Vec<Block>,
    _rx: broadcast::Receiver<Event>,
}

impl Session {
    fn new(tag: &str, dir: &Path, me: Hash160, blocks: &[Vec<RawTx>]) -> Self {
        let extra: Vec<Vec<RawTx>> = std::iter::once(vec![])
            .chain(blocks.iter().cloned())
            .collect();
        let times: Vec<u32> = (0..extra.len() as u32).map(|i| T0 + 120 * i).collect();
        let (chain, hashes, blocks) = make_chain(tag, 0, &times, &extra);
        let top = hashes.len() as u64 - 1;
        let (tx, rx) = broadcast::channel::<Event>(64);
        let ledger = Ledger::open(wallet_path(dir), Params::REGTEST).unwrap();
        let mut spv = SpvRuntime::new(
            Chain::Regtest,
            Arc::new(Side),
            None,
            tx,
            Box::new(|| 0),
            Some(ledger),
        )
        .with_chain_dir(chain)
        .with_watch(WatchSet {
            hash160s: vec![me],
            outpoints: Vec::new(),
        })
        .with_catchup_range(Some((0, top)));
        spv.on_event(tip(top, hashes[top as usize])).unwrap();
        Session {
            spv,
            hashes,
            blocks,
            _rx: rx,
        }
    }

    /// One catch-up pass; a block at a height in `silent` is not served.
    /// Returns the heights asked for and the number of transactions booked.
    fn catch_up(&mut self, silent: &[u64]) -> (Vec<u64>, usize) {
        let plan = self.spv.plan_hidden_catchup().unwrap().heights;
        let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
            .iter()
            .map(|(h, hash)| {
                let block = (!silent.contains(h)).then(|| self.blocks[*h as usize].clone());
                (*h, *hash, block)
            })
            .collect();
        let booked = self.spv.apply_hidden_catchup(&fetched).unwrap();
        (plan.iter().map(|(h, _)| *h).collect(), booked)
    }

    /// The network dropped every block above `fork`.
    fn reorg(&mut self, fork: u64) {
        self.spv
            .on_event(SpvEvent::Reorg { fork_height: fork })
            .unwrap();
    }

    fn top(&self) -> u32 {
        self.hashes.len() as u32 - 1
    }
}

/// A mint of `asset_id` whose units go outside the wallet; `me` gets the
/// change (that is how the wallet sees it at all).
fn mint_to_outside(asset_id: &str, me: Hash160, n: u32) -> RawTx {
    let mut tx = crafted_mint(asset_id, me, n);
    tx.outputs.insert(
        0,
        TxOut {
            value: 0,
            script: p2pkh(h160(&foreign())),
        },
    );
    tx
}

async fn the_asset(core: &Core) -> OwnedAsset {
    let owned = core.owned_assets().await.unwrap();
    assert_eq!(owned.len(), 1, "{owned:?}");
    owned[0].clone()
}

/// Mints in a block, a mint waiting, the create in a block.
fn state(a: &OwnedAsset) -> (u32, bool, bool) {
    (a.mints_confirmed, a.mint_pending, a.created_confirmed)
}

/// A restored wallet knows nothing but its addresses. The catch-up's full
/// blocks bring the create, a mint to this wallet and a mint to an outside
/// address; the asset is owned with two mints used, and the next mint is
/// number 3 (the owner's signature is over the supply of two).
#[tokio::test]
async fn a_restored_store_owns_the_asset_with_its_mints() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("restore").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let me = h160(&addr);
    let (create, id) = crafted_create(&payload("RESTORED", me, me, 5), me, 1);
    let blocks = [
        vec![create],
        vec![crafted_mint(&id, me, 2)],
        vec![],
        vec![mint_to_outside(&id, me, 3)],
    ];
    let mut s = Session::new("as7-restore", &dir, me, &blocks);
    synced(&core, s.top()).await;
    assert!(core.owned_assets().await.unwrap().is_empty());
    assert_eq!(refusal(core.draft_asset_mint(&id).await), NOT_OWNED);

    assert_eq!(s.catch_up(&[]), (vec![1, 2, 3, 4], 3));
    let a = the_asset(&core).await;
    assert_eq!(
        (a.asset_id.as_str(), a.name.as_str()),
        (id.as_str(), "RESTORED")
    );
    assert_eq!(state(&a), (2, false, true));
    assert_eq!((h160(&a.owner), h160(&a.target)), (me, me));
    let answer = wire(None);
    let d = core.draft_asset_mint(&id).await.unwrap();
    assert_eq!(d.mint_number, 3);
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    assert_eq!(answer.last().unwrap().tx_type, 10);
    core.stop();
}

/// Spec R3: an owner address that was never paid has no address row after
/// a restore; the look-ahead window finds it, and the mint signs with it.
#[tokio::test]
async fn a_restored_owner_that_was_never_paid_is_found() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("as7-owner").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let me = h160(&addr);
    let owner = core
        .new_receive_address()
        .await
        .unwrap_or_else(|e| panic!("a new address: {e}"));
    assert_ne!(h160(&owner), me);
    let n = Connection::open(wallet_path(&dir))
        .unwrap()
        .execute(
            "DELETE FROM addresses WHERE address = ?1",
            [owner.display(&Params::REGTEST)],
        )
        .unwrap();
    assert_eq!(n, 1, "the row a restore does not have");
    let (create, id) = crafted_create(&payload("UNPAID", h160(&owner), me, 5), me, 1);
    let mut s = Session::new("as7-owner", &dir, me, &[vec![create]]);
    synced(&core, s.top()).await;
    assert_eq!(s.catch_up(&[]), (vec![1], 1));
    let a = the_asset(&core).await;
    assert_eq!((h160(&a.owner), h160(&a.target)), (h160(&owner), me));
    let answer = wire(None);
    let d = core.draft_asset_mint(&id).await.unwrap();
    assert_eq!((h160(&d.owner), d.owner_imported), (h160(&owner), false));
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    assert_eq!(answer.last().unwrap().tx_type, 10);
    core.stop();
}

/// A restored create whose block is gone proves nothing any more: the
/// wallet did not send it, so the asset leaves the list and Mint refuses
/// until it is in a block again (spec card A7: "a creating tx reorged out
/// drops the asset").
#[tokio::test]
async fn a_restored_create_whose_block_is_gone_drops_the_asset() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("restore-reorg").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let me = h160(&addr);
    let (create, id) = crafted_create(&payload("REORGED", me, me, 5), me, 1);
    let mut s = Session::new("as7-drop", &dir, me, &[vec![create.clone()], vec![]]);
    s.catch_up(&[]);
    synced(&core, s.top()).await;
    assert_eq!(state(&the_asset(&core).await), (0, false, true));

    s.reorg(0);
    synced(&core, 0).await;
    assert!(core.owned_assets().await.unwrap().is_empty());
    assert_eq!(refusal(core.draft_asset_mint(&id).await), NOT_OWNED);

    mine(&dir, &[&create], 2);
    synced(&core, 2).await;
    assert_eq!(state(&the_asset(&core).await), (0, false, true));
    core.stop();
}

/// The wallet's own create keeps its row when its block is gone: listed as
/// not confirmed, and Mint waits for the first block. A mint reviewed
/// before the reorg sends nothing at its confirm.
#[tokio::test]
async fn an_own_create_whose_block_is_gone_waits_for_a_block_again() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("own-reorg").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let me = h160(&addr);
    let answer = wire(None);
    let c = core.draft_asset_create(request("OWNGONE")).await.unwrap();
    core.confirm(c.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("create confirm: {e}"));
    let create = answer.last().unwrap();
    let id = create.txid().to_display_hex();
    let mut s = Session::new("as7-own", &dir, me, &[vec![create], vec![]]);
    assert_eq!(s.catch_up(&[]).1, 1);
    synced(&core, s.top()).await;
    assert_eq!(state(&the_asset(&core).await), (0, false, true));
    let reviewed = core.draft_asset_mint(&id).await.unwrap();

    s.reorg(0);
    synced(&core, 0).await;
    let calls = answer.calls.load(Ordering::SeqCst);
    assert_eq!(state(&the_asset(&core).await), (0, false, false));
    assert_eq!(
        refusal(core.draft_asset_mint(&id).await),
        WAITING_FIRST_BLOCK
    );
    assert_eq!(
        confirm_refusal(core.confirm(reviewed.draft.id, pw()).await),
        "draft is stale: inputs changed",
        "the create's change it would have spent is no coin of a block now"
    );
    assert_eq!(
        answer.calls.load(Ordering::SeqCst),
        calls,
        "nothing was sent"
    );
    core.stop();
}

/// The supply counts only mints in a block. A mint reorged out is not
/// counted: it is waiting while the owner's signature fits the supply (it
/// is its turn again), also when this wallet did not send it (a restored
/// one), and the supply is right again once it is back in a block.
#[tokio::test]
async fn a_mint_whose_block_is_gone_is_not_counted_and_waits() {
    let _lock = lock().await;
    let (core, dir, me, id) = crafted_wallet("mint-reorg", "MINTGONE", 5).await;
    let answer = wire(None);
    let d = core.draft_asset_mint(&id).await.unwrap();
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    let mint = answer.last().unwrap();
    // As a restore has it: found in a block, not recorded as ours.
    let n = Connection::open(wallet_path(&dir))
        .unwrap()
        .execute(
            "UPDATE transactions SET is_own = 0 WHERE txid = ?1",
            [mint.txid().as_bytes().to_vec()],
        )
        .unwrap();
    assert_eq!(n, 1, "the mint row");
    mine(&dir, &[&mint], 7);
    // A second mint, signed over no supply this wallet can have.
    mine(&dir, &[&crafted_mint(&id, me, 9)], 8);
    synced(&core, 8).await;
    assert_eq!(state(&the_asset(&core).await), (2, false, true));

    let reorg = |fork_height: u64| {
        Ledger::open(wallet_path(&dir), Params::REGTEST)
            .unwrap()
            .apply(&LedgerEvent::Reorg { fork_height })
            .unwrap();
    };
    // Block 8 gone: one mint left. The other is no mint at this supply, so
    // it blocks nothing.
    reorg(7);
    synced(&core, 7).await;
    assert_eq!(state(&the_asset(&core).await), (1, false, true));
    assert_eq!(core.draft_asset_mint(&id).await.unwrap().mint_number, 2);

    // Block 7 gone as well: no mint counts, and the owner-signed one fits
    // the supply again, so it waits for its block.
    reorg(6);
    synced(&core, 6).await;
    assert_eq!(state(&the_asset(&core).await), (0, true, true));
    assert_eq!(refusal(core.draft_asset_mint(&id).await), MINT_PENDING);

    mine(&dir, &[&mint], 7);
    synced(&core, 7).await;
    assert_eq!(state(&the_asset(&core).await), (1, false, true));
    assert_eq!(core.draft_asset_mint(&id).await.unwrap().mint_number, 2);
    core.stop();
}

/// A6 review C4: an owner-signed mint of ours that was never mined can be
/// read by anyone. Its payload on a transaction of other inputs is no mint
/// (Core checks the payload's inputs hash), so it blocks nothing.
#[tokio::test]
async fn an_owners_payload_on_other_inputs_is_not_pending() {
    let _lock = lock().await;
    let (core, dir, me, id) = crafted_wallet("replay", "REPLAYED", 5).await;
    let answer = wire(None);
    let d = core.draft_asset_mint(&id).await.unwrap();
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    let ours = answer.last().unwrap();
    Ledger::open(wallet_path(&dir), Params::REGTEST)
        .unwrap()
        .apply(&LedgerEvent::Dropped { txid: ours.txid() })
        .unwrap();
    assert_eq!(state(&the_asset(&core).await), (0, false, true));

    let replay = special(10, ours.extra_payload.clone(), me, 9);
    assert_ne!(replay.txid(), ours.txid());
    seen_by(&dir, &replay, 3);
    assert_eq!(state(&the_asset(&core).await), (0, false, true));
    assert_eq!(core.draft_asset_mint(&id).await.unwrap().mint_number, 1);
    core.stop();
}

/// A6 review C5: the scan has settled at the tip, but a full block of this
/// session's range was not served yet. It can hold a mint this wallet has
/// not counted, so a mint waits (at the draft and at the confirm) until
/// the catch-up owes nothing.
#[tokio::test]
async fn a_mint_waits_for_the_full_block_catch_up() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("owed").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);
    let me = h160(&addr);
    let (create, id) = crafted_create(&payload("OWED", me, me, 5), me, 1);
    let blocks = [vec![create], vec![crafted_mint(&id, me, 2)], vec![]];
    let mut s = Session::new("as7-owed", &dir, me, &blocks);
    synced(&core, s.top()).await;
    let answer = wire(None);

    // The block with the mint was not served: one mint too few.
    assert_eq!(s.catch_up(&[2]), (vec![1, 2, 3], 1));
    assert_eq!(state(&the_asset(&core).await), (0, false, true));
    assert_eq!(refusal(core.draft_asset_mint(&id).await), NOT_SYNCED);

    // Served on the next pass.
    assert_eq!(s.catch_up(&[]), (vec![2], 1));
    assert_eq!(state(&the_asset(&core).await), (1, false, true));
    let d = core.draft_asset_mint(&id).await.unwrap();
    assert_eq!(d.mint_number, 2);

    // A new session's range is not checked yet when the confirm comes.
    let next = Session::new("as7-owed-2", &dir, me, &blocks);
    synced(&core, next.top()).await;
    assert_eq!(
        confirm_refusal(core.confirm(d.draft.id, pw()).await),
        NOT_SYNCED
    );
    assert_eq!(answer.calls.load(Ordering::SeqCst), 0, "nothing was sent");
    core.stop();
}
