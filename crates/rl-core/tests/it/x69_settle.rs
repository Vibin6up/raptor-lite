//! P6-X69 (X69-DESIGN §3.3, tests T1–T3): every scan path settles its
//! withheld entries from their verified full blocks.
//!
//! Before the card only the STARTUP scan resolved a withheld entry (a
//! matched transaction no peer delivered). The steady round's scan step
//! and the scan of a wallet that appeared mid-run (a restore or import
//! made while the app runs) never did: one bloom false positive capped
//! the resume marker below its height for good, and every later round
//! scanned again from there. Seen live on 11-27: a restored wallet's
//! marker sat 4 000 blocks below the tip for a whole evening.
//!
//! The rule the tests pin:
//! * a false positive (the full block does not pay the wallet) is dropped
//!   and caps nothing;
//! * a genuine payment is booked from its merkle-verified block and caps
//!   nothing either (the coin it adds is covered by the re-check);
//! * a block NO endpoint serves keeps the cap: without the bytes a
//!   payment cannot be told from a false positive, so the range is asked
//!   again (the "no wallet tx in the scanned range can be missed" rule).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rl_core::api::Event;
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBlockFetcher, MempoolPhase, PumpRound, PumpScanBatch, ScanBatch,
    ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::Block;
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{RawTx, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, TxStatus};

use super::scan_resume::{
    FakeFetcher, PAYEE, SpyWallet, growth_floor, make_chain, pay_tx, scanned_height, temp_dir,
    third_party_tx,
};

/// The live side's shape for a steady round: step 1 reports the tip,
/// step 2 scans from the STORED marker + 1 to the tip in one batch and
/// reports the range's withheld entries (the batch's `resume` is capped
/// below the lowest, `scanned` is not). `scan_batch` is the runtime's own
/// scan (the appeared wallet's, and the re-check). Every ask is recorded
/// as `(step 2?, start)`.
///
/// Review r1: `step` > 0 cuts `scan_batch` into batches of that many
/// blocks, and `fail_on_ask` (0 = never) makes the n-th `scan_batch` ask
/// fail, a peer error that cuts a re-check.
struct RoundSide {
    step: u64,
    fail_on_ask: AtomicU64,
    tip: AtomicU64,
    hashes: Vec<Hash256>,
    db_path: PathBuf,
    withheld: Vec<(Hash256, u64)>,
    asks: Mutex<Vec<(bool, u64)>>,
}

impl RoundSide {
    fn tip(&self) -> u64 {
        self.tip.load(Ordering::SeqCst)
    }

    fn withheld_in(&self, start: u64, end: u64) -> Vec<(Hash256, u64)> {
        self.withheld
            .iter()
            .filter(|(_, h)| *h >= start && *h <= end)
            .cloned()
            .collect()
    }

    fn stored_marker(&self) -> Option<u64> {
        WalletDb::open(&self.db_path)
            .unwrap()
            .settings_get("scanned_height")
            .unwrap()
            .and_then(|s| s.parse().ok())
    }

    fn asks(&self) -> Vec<(bool, u64)> {
        self.asks.lock().unwrap().clone()
    }
}

impl SpvSide for RoundSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        let tip = self.tip();
        Ok(HeaderPhase {
            tip,
            hash: self.hashes[(tip - 1) as usize],
            pow_verified_through: tip,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }
    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip)
    }
    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }
    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: None,
            live: true,
        })
    }
    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: self.tip(),
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }
    fn scan_batch(&self, _watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        let nth = {
            let mut asks = self.asks.lock().unwrap();
            asks.push((false, start));
            asks.iter().filter(|(step2, _)| !*step2).count() as u64
        };
        if nth == self.fail_on_ask.load(Ordering::SeqCst) {
            return Err(SpvError::Phase {
                phase: "scan",
                message: format!("injected failure on scan_batch ask {nth}"),
            });
        }
        let tip = self.tip();
        let end = match self.step {
            0 => tip,
            step => (start + step - 1).min(tip),
        };
        Ok(ScanBatch {
            scanned: end,
            events: Vec::new(),
            withheld: self.withheld_in(start, end),
            done: end >= tip,
        })
    }
    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }
    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }
    fn pump_round(&self) -> PumpRound {
        let tip = self.tip();
        let head = vec![SpvEvent::Tip {
            height: tip,
            hash: self.hashes[(tip - 1) as usize],
            pow_verified_through: tip,
            chainlocked_height: None,
            agreed: true,
        }];
        let mut scan = Vec::new();
        if let Some(marker) = self.stored_marker()
            && marker < tip
        {
            let start = marker + 1;
            self.asks.lock().unwrap().push((true, start));
            let withheld = self.withheld_in(start, tip);
            let resume = withheld
                .iter()
                .map(|(_, h)| h.saturating_sub(1))
                .min()
                .map_or(tip, |cap| cap.min(tip));
            scan.push(PumpScanBatch {
                events: Vec::new(),
                resume,
                scanned: tip,
                withheld,
            });
        }
        PumpRound {
            head,
            scan,
            tail: Vec::new(),
            mempool_skipped: false,
        }
    }
    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// One runtime over a 45-header chain whose block `at` carries `extra`;
/// the side's tip starts at 40.
/// Review r1: the rig's shape beyond the T1-T3 default.
struct Shape {
    /// The chain's length (the side's header hashes).
    len: u64,
    /// How many of those headers the header store holds (fewer than `len`
    /// leaves the heights above it without a stored header).
    stored: u64,
    /// The side's tip at the start.
    tip: u64,
    /// `RoundSide::step`.
    step: u64,
    /// A stored growth floor (a re-check is owed from it).
    floor: Option<u64>,
    /// Withheld entries beside the one at `at`.
    more_withheld: Vec<(Hash256, u64)>,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            len: 45,
            stored: 45,
            tip: 40,
            step: 0,
            floor: None,
            more_withheld: Vec::new(),
        }
    }
}

struct Rig {
    rt: SpvRuntime,
    side: Arc<RoundSide>,
    fetcher: Arc<FakeFetcher>,
    wallet: SpyWallet,
    db_path: PathBuf,
    ledger_path: PathBuf,
    hashes: Vec<Hash256>,
}

impl Rig {
    /// `marker`: the stored resume point (`None` = a wallet that was never
    /// scanned, its start is block 1). `attached`: the runtime already
    /// watches the wallet (a running wallet); `false` is the wallet that
    /// appears in the first round. `served`: the fetcher has block `at`.
    fn new(
        tag: &str,
        at: u64,
        extra: &RawTx,
        marker: Option<u64>,
        attached: bool,
        served: bool,
    ) -> Self {
        Self::build(tag, at, extra, marker, attached, served, Shape::default())
    }

    fn build(
        tag: &str,
        at: u64,
        extra: &RawTx,
        marker: Option<u64>,
        attached: bool,
        served: bool,
        shape: Shape,
    ) -> Self {
        let extras = HashMap::from([(at, extra.clone())]);
        let (chain_dir, hashes, blocks) = make_chain(tag, shape.len, &extras);
        // The same headers (the chain is a pure function of its inputs),
        // fewer of them in the store.
        let chain_dir = if shape.stored < shape.len {
            make_chain(&format!("{tag}-short"), shape.stored, &extras).0
        } else {
            chain_dir
        };
        let dir = temp_dir(&format!("{tag}-data"));
        let db_path = dir.join("wallet.sqlite");
        let ledger_path = dir.join("ledger.sqlite");
        let db = WalletDb::create(&db_path).unwrap();
        db.settings_set("scan_from", "1").unwrap();
        if let Some(m) = marker {
            db.settings_set("scanned_height", &m.to_string()).unwrap();
        }
        if let Some(f) = shape.floor {
            db.settings_set("scan_growth_floor", &f.to_string())
                .unwrap();
        }
        drop(db);
        let ledger = Ledger::create(&ledger_path, Params::REGTEST).unwrap();
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                rusqlite::params![Address::p2pkh(PAYEE).display(&Params::REGTEST)],
            )
            .unwrap();
        let idx = (at - 1) as usize;
        let block: &Block = &blocks[idx];
        let fetcher = Arc::new(if served {
            FakeFetcher::new(&[(block, &hashes[idx])])
        } else {
            FakeFetcher::new(&[])
        });
        let fetcher_dyn: Arc<dyn HiddenBlockFetcher> = fetcher.clone();
        let mut withheld = vec![(extra.txid(), at)];
        withheld.extend(shape.more_withheld.iter().cloned());
        let side = Arc::new(RoundSide {
            step: shape.step,
            fail_on_ask: AtomicU64::new(0),
            tip: AtomicU64::new(shape.tip),
            hashes: hashes.clone(),
            db_path: db_path.clone(),
            withheld,
            asks: Mutex::new(Vec::new()),
        });
        let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(256);
        let rt = SpvRuntime::new(
            Chain::Regtest,
            side.clone(),
            None,
            ev_tx,
            Box::new(|| 1_700_000_000u64),
            Some(ledger),
        )
        .with_wallet_db(Some(db_path.clone()))
        .with_chain_dir(chain_dir)
        .with_hidden_fetcher(Some(fetcher_dyn));
        let rt = if attached {
            rt.with_watch(WatchSet {
                hash160s: vec![PAYEE],
                ..Default::default()
            })
        } else {
            rt
        };
        let wallet = SpyWallet {
            payee: PAYEE,
            paid: Arc::new(Mutex::new(Vec::new())),
        };
        Self {
            rt,
            side,
            fetcher,
            wallet,
            db_path,
            ledger_path,
            hashes,
        }
    }

    fn round(&mut self) {
        self.rt.pump(&self.wallet).expect("the round completes");
    }

    fn marker(&self) -> u64 {
        scanned_height(&self.db_path)
    }

    fn fetches(&self, height: u64) -> u32 {
        self.fetcher.calls(self.hashes[(height - 1) as usize])
    }

    fn status(&self, txid: &Txid) -> Option<TxStatus> {
        status_of(&self.ledger_path, txid)
    }
}

fn status_of(ledger_path: &Path, txid: &Txid) -> Option<TxStatus> {
    Ledger::open(ledger_path, Params::REGTEST)
        .unwrap()
        .status_of(txid)
        .unwrap()
}

/// T1. A wallet restored while the app runs: its first scan (the round's
/// appear scan, blocks 1..=40) meets one bloom false positive at 12. The
/// scan settles it from the full block, fetched once, and the marker
/// reaches the tip. Before the card this path never resolved an entry:
/// the marker stayed at 11 and every round scanned again from 12.
#[test]
fn t1_appeared_wallet_scan_settles_a_false_positive() {
    let fp = third_party_tx();
    let mut rig = Rig::new("x69-t1", 12, &fp, None, false, true);

    rig.round();

    assert_eq!(
        rig.marker(),
        40,
        "the dropped false positive caps nothing: the marker is the tip"
    );
    assert_eq!(rig.fetches(12), 1, "the full block is fetched exactly once");
    assert_eq!(
        rig.status(&fp.txid()),
        None,
        "a third-party tx is not booked"
    );
    assert_eq!(
        rig.side.asks(),
        vec![(false, 1)],
        "one scan of the wallet's range, no second one"
    );
    assert_eq!(growth_floor(&rig.db_path), None);

    // Five new blocks: the scan step asks for them only.
    rig.side.tip.store(45, Ordering::SeqCst);
    rig.round();
    assert_eq!(
        rig.side.asks().last(),
        Some(&(true, 41)),
        "the next round scans the new blocks only"
    );
    assert_eq!(rig.marker(), 45);
    assert_eq!(
        rig.fetches(12),
        1,
        "the settled block is never fetched again"
    );
}

/// T2. A running wallet at 20: the round's scan step covers 21..=40 and a
/// peer withholds a false positive at 30, so the batch's stored resume
/// point is 29. The round resolves the entry and raises the marker to the
/// tip; the next round asks from the block after the tip. Before the card
/// the marker stayed at 29 and every round asked for 30 again.
#[test]
fn t2_scan_step_withheld_false_positive_is_resolved_in_the_round() {
    let fp = third_party_tx();
    let mut rig = Rig::new("x69-t2", 30, &fp, Some(20), true, true);

    rig.round();

    assert_eq!(
        rig.marker(),
        40,
        "the marker is raised once the entry is settled"
    );
    assert_eq!(rig.fetches(30), 1);
    assert_eq!(rig.status(&fp.txid()), None);
    assert_eq!(
        rig.side.asks(),
        vec![(true, 21)],
        "the scan step's one ask: nothing was booked, so no re-check"
    );
    assert_eq!(growth_floor(&rig.db_path), None);

    rig.side.tip.store(45, Ordering::SeqCst);
    rig.round();
    assert_eq!(rig.side.asks().last(), Some(&(true, 41)));
    assert_eq!(rig.marker(), 45);
    assert_eq!(rig.fetches(30), 1);
}

/// T3. The cap rule in a steady round. A GENUINE payment a peer withheld
/// at 30 is booked from its verified full block, once, and caps nothing:
/// the marker is the tip. The coin it added is covered by the round's
/// re-check (one more ask over the round's range, where this side
/// withholds the tx again: found booked, it is dropped). Before the card
/// a booked payment kept the cap for good.
#[test]
fn t3_genuine_withheld_payment_is_booked_once_and_caps_nothing() {
    let pay = pay_tx(&PAYEE, 0x73);
    let mut rig = Rig::new("x69-t3", 30, &pay, Some(20), true, true);

    rig.round();

    assert!(
        matches!(
            rig.status(&pay.txid()),
            Some(TxStatus::Confirmed | TxStatus::Final)
        ),
        "the payment is booked from the full block"
    );
    assert_eq!(rig.marker(), 40, "a booked payment caps nothing");
    assert_eq!(
        rig.side.asks(),
        vec![(true, 21), (false, 21)],
        "the scan step, then one re-check of the round's range for the new coin"
    );
    assert_eq!(growth_floor(&rig.db_path), None, "the re-check completed");
    assert!(
        rig.fetches(30) <= 2,
        "the scan step's fetch and the re-check's"
    );
    let rows: i64 = Ledger::open(&rig.ledger_path, Params::REGTEST)
        .unwrap()
        .db()
        .conn()
        .query_row("SELECT COUNT(*) FROM utxos", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1, "one coin, booked once");

    rig.side.tip.store(45, Ordering::SeqCst);
    rig.round();
    assert_eq!(rig.side.asks().last(), Some(&(true, 41)));
    assert_eq!(rig.marker(), 45);
}

/// T3, the other half (must not change): a withheld entry whose block NO
/// endpoint serves keeps the cap. The marker stays below it and the next
/// round asks for its height again.
#[test]
fn t3_unserved_withheld_block_keeps_the_cap_and_is_asked_again() {
    let ghost = pay_tx(&PAYEE, 0x74);
    let mut rig = Rig::new("x69-t3u", 30, &ghost, Some(20), true, false);

    rig.round();

    assert_eq!(rig.marker(), 29, "no bytes, no verdict: the cap stays");
    assert_eq!(rig.status(&ghost.txid()), None);

    rig.side.tip.store(45, Ordering::SeqCst);
    rig.round();
    assert_eq!(
        rig.side.asks().last(),
        Some(&(true, 30)),
        "the unsettled height is asked again"
    );
    assert_eq!(rig.marker(), 29);
}

// ---- review r1 ----

/// The stored re-check cursor (`scan_recheck_through`); empty is unset.
fn recheck_cursor(db_path: &Path) -> Option<u64> {
    WalletDb::open(db_path)
        .unwrap()
        .settings_get("scan_recheck_through")
        .unwrap()
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap())
}

/// T5 with a false positive in the first batch (review r1 C1). A re-check
/// of 1..=9000 in 1 000-block batches meets a withheld false positive at
/// block 12 and is cut at its eighth batch. Once the frontier is 4 000
/// blocks past the entry (the fifth batch) the re-check settles it from
/// the full block, so the cursor on disk is 6 000 (one batch behind) and
/// the next round goes on at 6 001. Before the fix the re-check had no
/// mid-pass resolve: the cursor stayed at 11 for the whole pass and the
/// next round checked the range again from block 12.
#[test]
fn t5_cut_recheck_resumes_above_a_false_positive_in_its_first_batch() {
    let fp = third_party_tx();
    let mut rig = Rig::build(
        "x69-t5fp",
        12,
        &fp,
        Some(9_000),
        true,
        true,
        Shape {
            len: 9_000,
            stored: 9_000,
            tip: 9_000,
            step: 1_000,
            floor: Some(0),
            more_withheld: Vec::new(),
        },
    );
    rig.side.fail_on_ask.store(8, Ordering::SeqCst);

    assert!(rig.rt.pump(&rig.wallet).is_err(), "the re-check is cut");

    assert_eq!(growth_floor(&rig.db_path), Some(0), "still owed");
    assert_eq!(rig.fetches(12), 1, "the entry's block was fetched mid-pass");
    assert_eq!(
        recheck_cursor(&rig.db_path),
        Some(6_000),
        "the cursor is one batch behind the cut, well above the settled entry"
    );
    assert_eq!(rig.marker(), 9_000, "the re-check never moves the marker");

    rig.side.fail_on_ask.store(0, Ordering::SeqCst);
    rig.round();

    let starts: Vec<u64> = rig.side.asks().iter().map(|(_, s)| *s).collect();
    assert_eq!(
        starts[8..],
        [6_001, 7_001, 8_001],
        "the next round goes on after the cursor: {starts:?}"
    );
    assert_eq!(rig.fetches(12), 1, "the settled block is not fetched again");
    assert_eq!(
        rig.status(&fp.txid()),
        None,
        "a third-party tx is not booked"
    );
    assert_eq!(rig.marker(), 9_000);
    assert_eq!(growth_floor(&rig.db_path), None, "the re-check is done");
    assert_eq!(recheck_cursor(&rig.db_path), None);
}

/// Review r1 C7. The round's scan step (21..=40) reports two withheld
/// entries: a false positive at 30, whose block is served, and one at 38,
/// a height the header store does not hold (it ends at 35). The first is
/// dropped; the second cannot be verified against anything and keeps the
/// cap: the marker is 37 and the next round asks from 38. Before the fix
/// the entry at 38 fell out of the list as soon as any other height was
/// planned, and the marker went to the tip past it.
#[test]
fn c7_withheld_height_without_a_stored_header_keeps_the_cap() {
    let fp = third_party_tx();
    let ghost = (Hash256::of(&[0xC7; 32]), 38);
    let mut rig = Rig::build(
        "x69-c7",
        30,
        &fp,
        Some(20),
        true,
        true,
        Shape {
            stored: 35,
            more_withheld: vec![ghost],
            ..Shape::default()
        },
    );

    rig.round();

    assert_eq!(rig.fetches(30), 1, "the served block is fetched once");
    assert_eq!(
        rig.marker(),
        37,
        "the unsettled entry at 38 still caps the marker"
    );

    rig.round();
    assert_eq!(
        rig.side.asks().last(),
        Some(&(true, 38)),
        "the next round asks for the capped height again"
    );
    assert_eq!(rig.fetches(30), 1, "the settled block is not fetched again");
}
