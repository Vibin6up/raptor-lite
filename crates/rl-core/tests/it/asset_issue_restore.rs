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
use rl_core::spv::{RuntimeWatch, ScanState, SpvEvent, SpvRuntime, WalletWatch, spv_scan_state};
use rl_core::{Chain, Params};
use rl_primitives::block::Block;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxOut};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::{Ledger, LedgerEvent};
use rusqlite::Connection;
use tokio::sync::broadcast;

use crate::asset_create::{
    COIN, SPORK_100, foreign, fund, hd_wallet, lock, request, seed_spork22, start_core,
};
use crate::asset_mint::{
    MINT_PENDING, NOT_OWNED, NOT_SYNCED, WAITING_FIRST_BLOCK, confirm_refusal, crafted_create,
    crafted_mint, crafted_wallet, h160, mine, p2pkh, payload, pw, refusal, seen_by, special,
    synced, wallet_path, wire,
};
use crate::core_guard::CoreOnly;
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

    /// The whole range served, booked as the app does it: on the open
    /// wallet, its address rows and window kept up.
    fn catch_up_wallet(&mut self) -> usize {
        let plan = self.spv.plan_hidden_catchup().unwrap().heights;
        let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
            .iter()
            .map(|(h, hash)| (*h, *hash, Some(self.blocks[*h as usize].clone())))
            .collect();
        self.spv
            .catch_up_hidden_batch(&RuntimeWatch, &fetched)
            .unwrap()
    }

    /// The session stores its scan records in the wallet's file and watches
    /// what the open wallet does.
    fn with_wallet(self, dir: &Path) -> Self {
        Session {
            spv: self
                .spv
                .with_wallet_db(Some(wallet_path(dir)))
                .with_watch(RuntimeWatch.watch().unwrap()),
            ..self
        }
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

/// Delete the address rows `sql` names (`?1`), as a restore does not have
/// them.
fn forget(dir: &Path, sql: &str, param: &str) -> usize {
    Connection::open(wallet_path(dir))
        .unwrap()
        .execute(&format!("DELETE FROM addresses WHERE {sql}"), [param])
        .unwrap()
}

/// The wallet's coin at `tx`:`vout`: its address, its asset, spent or not.
fn coin(dir: &Path, tx: &RawTx, vout: u32) -> Option<(String, Option<String>, bool)> {
    Connection::open(wallet_path(dir))
        .unwrap()
        .query_row(
            "SELECT address, asset_id, spent_by_txid IS NOT NULL FROM utxos
             WHERE txid = ?1 AND vout = ?2",
            rusqlite::params![tx.txid().as_bytes().to_vec(), vout],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
}

/// A7 review C1: the mint pays an address of this wallet that has no row
/// (a restored wallet's look-ahead address). The confirm stores the row, so
/// the units show: for a target that is the asset's owner, and for one that
/// is only in the window.
#[tokio::test]
async fn minted_units_for_an_own_address_without_a_row_show() {
    let _lock = lock().await;
    for (n, owned_by_target) in [true, false].into_iter().enumerate() {
        let (core, dir) = hd_wallet(&format!("as7-target{n}")).await;
        seed_spork22(&dir, Some(SPORK_100));
        let addr = core.receive_address(None).await;
        fund(&dir, &addr, 500 * COIN, 0);
        let me = h160(&addr);
        let target = core
            .new_receive_address()
            .await
            .unwrap_or_else(|e| panic!("a new address: {e}"));
        let text = target.display(&Params::REGTEST);
        assert_eq!(forget(&dir, "address = ?1", &text), 1);
        let owner = if owned_by_target { h160(&target) } else { me };
        let p = payload("UNSEEN", owner, h160(&target), 5);
        let (create, id) = crafted_create(&p, me, 1);
        let mut s = Session::new(&format!("as7-target{n}"), &dir, me, &[vec![create]]);
        synced(&core, s.top()).await;
        assert_eq!(s.catch_up(&[]), (vec![1], 1));
        let answer = wire(None);
        let d = core.draft_asset_mint(&id).await.unwrap();
        assert!(d.target_in_wallet, "{owned_by_target}");
        assert_eq!(
            forget(&dir, "address = ?1", &text),
            0,
            "a draft stores nothing"
        );
        core.confirm(d.draft.id, pw())
            .await
            .unwrap_or_else(|e| panic!("mint confirm: {e}"));
        let mint = answer.last().unwrap();
        mine(&dir, &[&mint], 2);
        assert_eq!(
            coin(&dir, &mint, 0),
            Some((text, Some(id.clone()), false)),
            "{owned_by_target}"
        );
        let held = core.assets().await;
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!((&held[0].asset_id, held[0].balance), (&id, p.amount));
        core.stop();
    }
}

/// A7 review C6: after a restore an address that only hidden txs paid has
/// no row. The catch-up marks it first, so its coin is recorded, the window
/// grows, the hidden tx paying an address only the grown window holds is
/// found in the same blocks, and so is the hidden tx that spends that coin
/// and pays nobody here. The blocks from the first of them up are owed a
/// check with the wider window, and the scan is not settled until it ran.
#[tokio::test]
async fn hidden_payments_to_addresses_without_a_row_are_booked() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("as7-payees").await;
    let addr = core.receive_address(None).await;
    let me = h160(&addr);
    let window = || RuntimeWatch.watch().unwrap().hash160s;
    // A look-ahead address that grows the window when it is paid, and an
    // address only the grown window holds.
    let before = window();
    let (first, beyond) = before
        .iter()
        .filter(|h| **h != me)
        .find_map(|h| {
            RuntimeWatch.mark_paid(h).unwrap();
            let new = window().into_iter().find(|x| !before.contains(x))?;
            Some((*h, new))
        })
        .expect("an address that grows the window");
    core.stop();
    forget(&dir, "address != ?1", &addr.display(&Params::REGTEST));
    let core = CoreOnly::new(start_core(&dir));
    assert!(window().contains(&first) && !window().contains(&beyond));

    let (create, id) = crafted_create(&payload("PAYEES", me, me, 5), first, 1);
    let second = crafted_mint(&id, beyond, 2);
    let mut spend = crafted_mint(&id, h160(&foreign()), 3);
    spend.inputs[0].prev_out = OutPoint {
        txid: second.txid(),
        vout: 0,
    };
    let blocks = [
        vec![],
        vec![create.clone()],
        vec![second.clone()],
        vec![spend],
    ];
    let mut s = Session::new("as7-payees", &dir, me, &blocks).with_wallet(&dir);
    let top = s.top().to_string();
    let setting = |key: &str, write: Option<&str>| -> Option<String> {
        let conn = Connection::open(wallet_path(&dir)).unwrap();
        if let Some(v) = write {
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                [key, v],
            )
            .unwrap();
        }
        conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .ok()
    };
    setting("scanned_height", Some(&top));
    synced(&core, s.top()).await;
    assert_eq!(s.catch_up_wallet(), 3);
    let text = |h: Hash160| rl_core::Address::p2pkh(h).display(&Params::REGTEST);
    assert_eq!(coin(&dir, &create, 0), Some((text(first), None, false)));
    assert_eq!(coin(&dir, &second, 0), Some((text(beyond), None, true)));
    assert!(window().contains(&beyond));
    assert_eq!(setting("scan_growth_floor", None).as_deref(), Some("1"));
    assert_eq!(spv_scan_state(), Some(ScanState::Recheck));

    // The same blocks again: nothing new, nothing owed for them.
    setting("scan_growth_floor", Some(""));
    let mut again = Session::new("as7-payees-2", &dir, me, &blocks).with_wallet(&dir);
    assert_eq!(again.catch_up_wallet(), 0);
    assert_eq!(setting("scan_growth_floor", None).as_deref(), Some(""));
    core.stop();
}

/// P6-X69f (A7 review N2): the window grows at a hidden tx, a NORMAL tx above
/// it pays an address of the grown window, and a hidden tx above that spends
/// the coin and pays nobody here. Only the re-check finds the coin, so the
/// blocks above the growth are read once more after it, and only once more.
#[tokio::test]
async fn blocks_above_a_hidden_growth_are_read_again() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("x69f-n2").await;
    let addr = core.receive_address(None).await;
    let me = h160(&addr);
    let window = || RuntimeWatch.watch().unwrap().hash160s;
    let before = window();
    let (first, beyond) = before
        .iter()
        .filter(|h| **h != me)
        .find_map(|h| {
            RuntimeWatch.mark_paid(h).unwrap();
            let new = window().into_iter().find(|x| !before.contains(x))?;
            Some((*h, new))
        })
        .expect("an address that grows the window");
    core.stop();
    forget(&dir, "address != ?1", &addr.display(&Params::REGTEST));
    let core = CoreOnly::new(start_core(&dir));

    let (create, id) = crafted_create(&payload("REREAD", me, me, 5), first, 1);
    let mut normal = create.clone();
    normal.tx_type = 0;
    normal.extra_payload = vec![];
    normal.inputs[0].prev_out.vout += 7;
    normal.outputs = vec![TxOut {
        value: COIN,
        script: p2pkh(beyond),
    }];
    let mut spend = crafted_mint(&id, h160(&foreign()), 3);
    spend.inputs[0].prev_out = OutPoint {
        txid: normal.txid(),
        vout: 0,
    };
    let blocks = [vec![], vec![create], vec![normal.clone()], vec![spend]];
    let mut s = Session::new("x69f-n2", &dir, me, &blocks).with_wallet(&dir);
    let top = s.top();
    Connection::open(wallet_path(&dir))
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('scanned_height', ?1)",
            [top.to_string()],
        )
        .unwrap();
    synced(&core, top).await;
    assert_eq!(s.catch_up_wallet(), 1, "the create");

    // The re-check from the growth: it books the normal payment, with the
    // grown window.
    RuntimeWatch.mark_paid(&beyond).unwrap();
    let hash = s.hashes[3];
    s.spv
        .on_event(SpvEvent::ScanTx {
            tx: normal.clone(),
            height: 3,
            block_hash: hash,
        })
        .unwrap();
    let mut s = s.with_wallet(&dir);
    assert_eq!(coin(&dir, &normal, 0).map(|c| c.2), Some(false));

    // The blocks above the growth again (block 2 itself is not read again):
    // the spend is found, and nothing is left to read.
    let plan: Vec<u64> = (s.spv.plan_hidden_catchup().unwrap().heights.iter())
        .map(|(h, _)| *h)
        .collect();
    assert_eq!(plan, vec![3, 4]);
    assert_eq!(s.catch_up_wallet(), 1, "the spend");
    assert_eq!(coin(&dir, &normal, 0).map(|c| c.2), Some(true));
    assert!(s.spv.plan_hidden_catchup().unwrap().heights.is_empty());
    core.stop();
}

/// The wallet's own create or mint has every row from its confirm: its
/// block is booked and owes no check.
#[tokio::test]
async fn an_own_mint_in_a_block_owes_no_check() {
    let _lock = lock().await;
    let (core, dir, me, id) = crafted_wallet("as7-ownmint", "OWNMINT", 5).await;
    let answer = wire(None);
    let d = core.draft_asset_mint(&id).await.unwrap();
    core.confirm(d.draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("mint confirm: {e}"));
    let mint = answer.last().unwrap();
    let mut s = Session::new("as7-ownmint", &dir, me, &[vec![mint]]).with_wallet(&dir);
    assert_eq!(s.catch_up_wallet(), 1);
    let floor: Option<String> = Connection::open(wallet_path(&dir))
        .unwrap()
        .query_row(
            "SELECT value FROM settings WHERE key = 'scan_growth_floor'",
            [],
            |r| r.get(0),
        )
        .ok();
    assert!(floor.as_deref().is_none_or(str::is_empty), "{floor:?}");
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
