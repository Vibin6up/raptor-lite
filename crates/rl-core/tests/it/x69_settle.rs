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

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rand::SeedableRng;
use rand::rngs::StdRng;
use rl_core::api::Event;
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBlockFetcher, MempoolPhase, PumpRound, PumpScanBatch, ScanBatch,
    ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide, WalletWatch,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::Block;
use rl_primitives::hash::{Hash160, Hash256, hash160};
use rl_primitives::tx::{OutPoint, RawTx, Txid};
use rl_spv::bloom::policy::{self, WatchSet};
use rl_spv::scan::scanner::script_pushes;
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
    x69e: X69e,
}

/// P6-X69e: what the tests at the end of this file add to the side (the
/// default is the T1-T5 side).
#[derive(Default)]
struct X69e {
    /// Transactions in blocks: every batch over their height whose watch
    /// matches one (an output's address, a spent coin) delivers it, or
    /// reports it withheld (`true`).
    txs: Mutex<Vec<(u64, RawTx, bool)>>,
    /// The set the live side's step 2 and mempool phase run with: the last
    /// one a scan or `extend_watch` was handed.
    last_watch: Mutex<WatchSet>,
    /// The session's later passes: one entry per ask at `tip + 1`, with
    /// the transaction it delivers. Only the last of them is `done`.
    late: Mutex<VecDeque<(u64, RawTx)>>,
    /// The session never says `done`.
    never_done: AtomicBool,
    /// `prune_after_scan` calls.
    prunes: AtomicU64,
    /// P6-X107: the heights through this one were asked for with this watch
    /// by a session that a switch ended; only a second ask (the re-check)
    /// runs there with the set the runtime hands over.
    session1: Mutex<Option<(u64, WatchSet)>>,
    /// P6-X157: match through the real two-peer split's filters with the
    /// items Core tests ([`core_match`]) instead of the watch's lists.
    filters: AtomicBool,
    /// P6-X157: the ledger whose state [`Self::at_recheck`] records.
    ledger: Mutex<Option<PathBuf>>,
    /// P6-X157: the ledger's (unspent sum, tx rows) at the first ask over
    /// heights already asked for (the re-check), before it is served: what
    /// the main pass left.
    at_recheck: Mutex<Option<(i64, i64)>>,
}

impl X69e {
    fn batch(
        &self,
        hashes: &[Hash256],
        start: u64,
        end: u64,
        again: bool,
    ) -> (Vec<SpvEvent>, Vec<(Hash256, u64)>) {
        let session1 = self.session1.lock().unwrap();
        let last = self.last_watch.lock().unwrap();
        let watch = match &*session1 {
            Some((through, first)) if !again && end <= *through => first,
            _ => &*last,
        };
        let (mut events, mut withheld) = (Vec::new(), Vec::new());
        let filters = self.filters.load(Ordering::SeqCst);
        for (height, tx, held) in self.txs.lock().unwrap().iter() {
            let matched = if filters {
                core_match(watch, tx)
            } else {
                let pays = watch.hash160s.iter().any(|h| pays(tx, h));
                let spends = tx
                    .inputs
                    .iter()
                    .any(|i| watch.outpoints.contains(&i.prev_out));
                pays || spends
            };
            if !(start..=end).contains(height) || !matched {
                continue;
            }
            match *held {
                true => withheld.push((tx.txid(), *height)),
                false => events.push(scan_tx(hashes, *height, tx)),
            }
        }
        (events, withheld)
    }

    /// P6-X157: record what the main pass left, once, at the re-check's
    /// first ask.
    fn snap_recheck(&self) {
        let mut at = self.at_recheck.lock().unwrap();
        if at.is_none()
            && let Some(path) = &*self.ledger.lock().unwrap()
        {
            *at = Some(book_state(path));
        }
    }
}

/// P6-X157: a peer's view of `tx`, as Core's BIP37 matcher sees it
/// (`CBloomFilter::IsRelevantAndUpdate`, `BLOOM_UPDATE_NONE`): the txid,
/// every output script's data pushes, every input's prevout and every
/// scriptSig push, tested against each share filter of the real two-peer
/// split of `watch` (`policy::load`, fixed key and seed). Delivered when
/// any peer's filter matches.
fn core_match(watch: &WatchSet, tx: &RawTx) -> bool {
    let load = policy::load(
        watch,
        &[0usize, 1],
        &[0x57; 32],
        &mut StdRng::seed_from_u64(157),
    )
    .unwrap();
    let mut items: Vec<Vec<u8>> = vec![tx.txid().as_bytes().to_vec()];
    for o in &tx.outputs {
        items.extend(script_pushes(&o.script).map(<[u8]>::to_vec));
    }
    for i in &tx.inputs {
        let mut prevout = i.prev_out.txid.as_bytes().to_vec();
        prevout.extend(i.prev_out.vout.to_le_bytes());
        items.push(prevout);
        items.extend(script_pushes(&i.script_sig).map(<[u8]>::to_vec));
    }
    load.filters()
        .iter()
        .any(|f| items.iter().any(|item| f.contains(item)))
}

/// P6-X157: the ledger's unspent sum and its tx row count.
fn book_state(ledger_path: &Path) -> (i64, i64) {
    let ledger = Ledger::open(ledger_path, Params::REGTEST).unwrap();
    let conn = ledger.db().conn();
    let unspent = conn
        .query_row(
            "SELECT COALESCE(SUM(amount_sat), 0) FROM utxos WHERE spent_by_txid IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let txs = conn
        .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
        .unwrap();
    (unspent, txs)
}

fn pays(tx: &RawTx, h: &Hash160) -> bool {
    tx.outputs
        .iter()
        .any(|o| o.script.len() == 25 && o.script[3..23] == h.as_bytes()[..])
}

fn scan_tx(hashes: &[Hash256], height: u64, tx: &RawTx) -> SpvEvent {
    {
        let __x162 = tx.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height,
            block_hash: hashes[(height - 1) as usize],
        }
    }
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
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        *self.x69e.last_watch.lock().unwrap() = watch.clone();
        let (nth, again) = {
            let mut asks = self.asks.lock().unwrap();
            let again = asks.contains(&(false, start));
            asks.push((false, start));
            let nth = asks.iter().filter(|(step2, _)| !*step2).count() as u64;
            (nth, again)
        };
        if again {
            self.x69e.snap_recheck();
        }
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
        let (mut events, gated) = self.x69e.batch(&self.hashes, start, end, again);
        let mut late = self.x69e.late.lock().unwrap();
        if start > tip
            && let Some((height, tx)) = late.pop_front()
        {
            events.push(scan_tx(&self.hashes, height, &tx));
        }
        let mut withheld = self.withheld_in(start, end);
        withheld.extend(gated);
        Ok(ScanBatch {
            scanned: end,
            events,
            withheld,
            done: end >= tip && late.is_empty() && !self.x69e.never_done.load(Ordering::SeqCst),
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
            let (events, gated) = self.x69e.batch(&self.hashes, start, tip, false);
            let mut withheld = self.withheld_in(start, tip);
            withheld.extend(gated);
            let resume = withheld
                .iter()
                .map(|(_, h)| h.saturating_sub(1))
                .min()
                .map_or(tip, |cap| cap.min(tip));
            scan.push(PumpScanBatch {
                events,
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
    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        *self.x69e.last_watch.lock().unwrap() = watch.clone();
        Ok(())
    }
    fn prune_after_scan(&self, _min_wallet_tx: Option<u64>) {
        self.x69e.prunes.fetch_add(1, Ordering::SeqCst);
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
            x69e: X69e::default(),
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
                keyed: Default::default(),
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

// ---- P6-X69e (X69 review C3, C4; X69-d1's C8 test; X64a review F2) ----

/// Not in the wallet's window until a payment to [`PAYEE`] widens it.
const FAR: Hash160 = Hash160::from_stored([0xF4; 20]);

/// `prev`'s output 0 spent to a third party: only a watch that holds the
/// coin's outpoint finds it.
fn spend_of(prev: &RawTx) -> RawTx {
    let mut tx = third_party_tx();
    tx.inputs[0].prev_out = OutPoint {
        txid: prev.txid(),
        vout: 0,
    };
    tx
}

/// The wallet as the product reads it: its addresses, and the ledger's
/// unspent coins. With `widens`, a payment to [`PAYEE`] derives [`FAR`].
struct BookWallet {
    ledger_path: PathBuf,
    widens: bool,
    hashes: Mutex<Vec<Hash160>>,
    /// The process dies at this many marks (0: never).
    dies_at_mark: AtomicU64,
    marks: AtomicU64,
    /// P6-X157: the addresses' serialized pubkeys (the product's
    /// `watch_set` lists them beside the hash160s).
    pubkeys: Mutex<Vec<Vec<u8>>>,
    /// P6-X157: read the coins as the product's `watch_set` does
    /// (`Ledger::watched_outpoints_on`: a spent coin stays watched until its
    /// spend is Final, P6-M5) instead of the unspent ones only.
    product_outpoints: AtomicBool,
}

impl BookWallet {
    fn new(rig: &Rig, widens: bool) -> Self {
        rig.ledger_conn(|c| {
            c.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 1, ?1)",
                rusqlite::params![Address::p2pkh(FAR).display(&Params::REGTEST)],
            )
            .unwrap()
        });
        Self {
            ledger_path: rig.ledger_path.clone(),
            widens,
            hashes: Mutex::new(vec![PAYEE]),
            dies_at_mark: AtomicU64::new(0),
            marks: AtomicU64::new(0),
            pubkeys: Mutex::new(Vec::new()),
            product_outpoints: AtomicBool::new(false),
        }
    }
}

impl WalletWatch for BookWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let ledger = Ledger::open(&self.ledger_path, Params::REGTEST).unwrap();
        if self.product_outpoints.load(Ordering::SeqCst) {
            return Ok(WatchSet {
                hash160s: self.hashes.lock().unwrap().clone(),
                outpoints: Ledger::watched_outpoints_on(ledger.db().conn()).unwrap(),
                keyed: Default::default(),
                pubkeys: self.pubkeys.lock().unwrap().clone(),
            });
        }
        let outpoints = ledger
            .db()
            .conn()
            .prepare("SELECT txid, vout FROM utxos WHERE spent_by_txid IS NULL")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, u32>(1)?)))
            .unwrap()
            .map(|row| {
                let (txid, vout) = row.unwrap();
                OutPoint {
                    txid: Hash256::from_stored(txid.try_into().unwrap()),
                    vout,
                }
            })
            .collect();
        Ok(WatchSet {
            hash160s: self.hashes.lock().unwrap().clone(),
            outpoints,
            keyed: Default::default(),
            pubkeys: self.pubkeys.lock().unwrap().clone(),
        })
    }
    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        let nth = self.marks.fetch_add(1, Ordering::SeqCst) + 1;
        assert_ne!(nth, self.dies_at_mark.load(Ordering::SeqCst), "the kill");
        let mut hashes = self.hashes.lock().unwrap();
        if self.widens && *hash == PAYEE && !hashes.contains(&FAR) {
            hashes.push(FAR);
        }
        Ok(())
    }
}

impl Rig {
    fn ledger_conn<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> T) -> T {
        f(Ledger::open(&self.ledger_path, Params::REGTEST)
            .unwrap()
            .db()
            .conn())
    }

    fn booked(&self, tx: &RawTx) -> bool {
        matches!(
            self.status(&tx.txid()),
            Some(TxStatus::Confirmed | TxStatus::Final)
        )
    }

    fn unspent(&self) -> i64 {
        self.ledger_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM utxos WHERE spent_by_txid IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap()
        })
    }

    fn setting(&self, key: &str) -> Option<String> {
        WalletDb::open(&self.db_path)
            .unwrap()
            .settings_get(key)
            .unwrap()
            .filter(|v| !v.is_empty())
    }

    fn set(&self, key: &str, value: &str) {
        WalletDb::open(&self.db_path)
            .unwrap()
            .settings_set(key, value)
            .unwrap();
    }

    fn txs(&self, txs: &[(u64, &RawTx, bool)]) {
        *self.side.x69e.txs.lock().unwrap() = txs
            .iter()
            .map(|(h, tx, held)| (*h, (*tx).clone(), *held))
            .collect();
    }

    /// The starts the runtime's own scan (not step 2) has asked for.
    fn scan_starts(&self) -> Vec<u64> {
        let asks = self.side.asks();
        asks.iter().filter(|a| !a.0).map(|a| a.1).collect()
    }
}

/// C3: a peer error right after the first batch that books a coin (a first
/// scan at the app's start, and one of a wallet that appeared mid-run),
/// before the next batch's watch read. A spend of that coin, in the same
/// batch's blocks, needs the re-check, so the floor must be stored. Before,
/// it was not: the scan went on above the batch and the coin stayed on offer.
#[test]
fn x69e_c3_a_cut_after_the_first_coin_batch_leaves_the_floor() {
    for startup in [true, false] {
        let fp = third_party_tx();
        let shape = Shape {
            step: 10,
            ..Shape::default()
        };
        let mut rig = Rig::build("x69e-c3", 12, &fp, None, false, true, shape);
        let wallet = BookWallet::new(&rig, false);
        let coin = pay_tx(&PAYEE, 0xC3);
        let spend = spend_of(&coin);
        rig.txs(&[(5, &coin, false), (8, &spend, false)]);
        let go = |rig: &mut Rig| match startup {
            true => rig.rt.startup(&wallet),
            false => rig.rt.pump(&wallet),
        };

        rig.side.fail_on_ask.store(2, Ordering::SeqCst);
        assert!(go(&mut rig).is_err(), "cut after batch 1..=10");
        assert_eq!(rig.marker(), 10, "the batch's resume point stands");
        assert!(rig.booked(&coin));
        assert_eq!(rig.unspent(), 1);
        assert_eq!(growth_floor(&rig.db_path), Some(0), "startup {startup}");

        rig.side.fail_on_ask.store(0, Ordering::SeqCst);
        go(&mut rig).expect("the resumed scan completes");
        rig.rt.pump(&wallet).expect("a round completes");
        assert!(rig.booked(&spend), "startup {startup}: the spend is found");
        assert_eq!(rig.unspent(), 0);
        assert_eq!(rig.marker(), 40);
        assert_eq!(growth_floor(&rig.db_path), None, "the re-check is done");
    }
}

/// P6-X107: a switch in the middle of a scan, which the runtime does not
/// see. The requests of the session it ended, through block 20, all went
/// out with the watch that session started with: they deliver the coin at
/// 5, but not its spend at 18, nor the payment at 19 to the address the
/// coin's payment derived. The next session covers only 21 and up. The
/// floor that the coin stored is there when the pass ends (here the
/// re-check is cut, as by a peer error), and the re-check finds both.
#[test]
fn x107_what_a_switched_session_passed_is_found_by_the_recheck() {
    for startup in [true, false] {
        let fp = third_party_tx();
        let shape = Shape {
            step: 10,
            ..Shape::default()
        };
        let mut rig = Rig::build("x107-switch", 12, &fp, None, false, true, shape);
        let wallet = BookWallet::new(&rig, true);
        let coin = pay_tx(&PAYEE, 0xC3);
        let spend = spend_of(&coin);
        let far = pay_tx(&FAR, 0xFA);
        rig.txs(&[(5, &coin, false), (18, &spend, false), (19, &far, false)]);
        let first = WatchSet {
            hash160s: vec![PAYEE],
            keyed: Default::default(),
            ..WatchSet::default()
        };
        *rig.side.x69e.session1.lock().unwrap() = Some((20, first));
        let go = |rig: &mut Rig| match startup {
            true => rig.rt.startup(&wallet),
            false => rig.rt.pump(&wallet),
        };

        rig.side.fail_on_ask.store(5, Ordering::SeqCst);
        let _ = go(&mut rig);
        assert_eq!(rig.scan_starts(), [1, 11, 21, 31, 1], "startup {startup}");
        assert_eq!(rig.marker(), 40, "the pass is done");
        assert!(rig.booked(&coin));
        assert!(!rig.booked(&spend) && !rig.booked(&far));
        assert_eq!(growth_floor(&rig.db_path), Some(0), "startup {startup}");

        rig.side.fail_on_ask.store(0, Ordering::SeqCst);
        go(&mut rig).expect("the re-check completes");
        rig.rt.pump(&wallet).expect("a round completes");
        assert!(rig.booked(&spend), "startup {startup}: the spend is found");
        assert!(rig.booked(&far), "startup {startup}: the payment is found");
        assert_eq!(rig.unspent(), 1, "only the later payment's coin");
        assert_eq!(rig.marker(), 40);
        assert_eq!(growth_floor(&rig.db_path), None, "the re-check is done");
    }
}

/// C3, the steady round: step 2 (21..=40) books a coin and the process dies
/// before the round's end stores the floor (at its mark of the coin's
/// address, the second). And only for a coin that is not booked yet: the
/// same blocks asked again (a lowered marker) owe no re-check.
#[test]
fn x69e_c3_a_round_cut_after_step_2_booked_a_coin_leaves_the_floor() {
    let fp = third_party_tx();
    let mut rig = Rig::new("x69e-c3-step2", 12, &fp, Some(20), true, true);
    let wallet = BookWallet::new(&rig, false);
    let coin = pay_tx(&PAYEE, 0xC4);
    let spend = spend_of(&coin);
    rig.txs(&[(25, &coin, false), (30, &spend, false)]);
    rig.side.extend_watch(&wallet.watch().unwrap()).unwrap();

    wallet.dies_at_mark.store(2, Ordering::SeqCst);
    let round = std::panic::AssertUnwindSafe(|| rig.rt.pump(&wallet));
    assert!(std::panic::catch_unwind(round).is_err(), "killed");
    assert!(rig.booked(&coin));
    assert_eq!(rig.marker(), 40);
    assert_eq!(growth_floor(&rig.db_path), Some(20));

    rig.rt.pump(&wallet).expect("the next round completes");
    assert!(rig.booked(&spend), "the spend is found");
    assert_eq!(rig.unspent(), 0);
    assert_eq!(rig.scan_starts(), vec![21], "one re-check of the range");
    assert_eq!(growth_floor(&rig.db_path), None);

    rig.set("scanned_height", "20");
    rig.rt.pump(&wallet).expect("the re-asked round completes");
    assert_eq!(rig.side.asks().last(), Some(&(true, 21)));
    assert_eq!(rig.scan_starts(), vec![21], "nothing new was booked");
    assert_eq!(rig.marker(), 40);
}

/// C4: a wallet restored while the app runs, its first scan cut at block 40.
/// The rest (41..=100) finds a payment that widens the window by an address
/// also paid at block 10. With the round's own floor (40) the re-check never
/// reached block 10. A wallet whose first scan has settled only re-checks
/// what the round added.
#[test]
fn x69e_c4_a_resumed_first_scan_rechecks_from_the_wallets_start() {
    for (pending, first) in [("1", 1), ("0", 41)] {
        let fp = third_party_tx();
        let shape = Shape {
            len: 100,
            stored: 100,
            tip: 100,
            step: 10,
            ..Shape::default()
        };
        let mut rig = Rig::build("x69e-c4", 95, &fp, None, false, true, shape);
        rig.set("first_scan_pending", pending);
        let wallet = BookWallet::new(&rig, true);
        let low = pay_tx(&FAR, 0xC5);
        let near = pay_tx(&PAYEE, 0xC6);
        rig.txs(&[(10, &low, false), (80, &near, false)]);

        rig.side.fail_on_ask.store(5, Ordering::SeqCst);
        assert!(rig.rt.pump(&wallet).is_err(), "the first scan is cut");
        assert_eq!(rig.marker(), 40);
        assert_eq!(growth_floor(&rig.db_path), None, "nothing grew yet");
        let cut = rig.scan_starts().len();

        rig.side.fail_on_ask.store(0, Ordering::SeqCst);
        while rig.marker() < 100 || growth_floor(&rig.db_path).is_some() {
            rig.rt.pump(&wallet).expect("the round completes");
        }
        assert!(rig.booked(&near));
        assert_eq!(rig.booked(&low), first == 1, "pending {pending}");
        assert_eq!(
            rig.scan_starts()[cut..].iter().min(),
            Some(&first),
            "pending {pending}: the re-check's first block"
        );
        assert_eq!(rig.setting("first_scan_pending").as_deref(), Some("0"));
    }
}

/// C4, in the re-check itself: a first scan's re-check (from 50, owed for a
/// coin) books a payment that widens the window. It goes on from the
/// wallet's start, and only then is the floor cleared.
#[test]
fn x69e_c4_a_recheck_that_widens_goes_on_from_the_wallets_start() {
    let mut rig = f2_rig("x69e-c4-recheck");
    rig.set("first_scan_pending", "1");
    let wallet = BookWallet::new(&rig, true);
    let low = pay_tx(&FAR, 0xC7);
    let near = pay_tx(&PAYEE, 0xC9);
    rig.txs(&[(10, &low, false)]);
    *rig.side.x69e.late.lock().unwrap() = VecDeque::from([(55, near.clone())]);

    rig.rt.pump(&wallet).expect("the round completes");
    let starts = rig.scan_starts();
    assert_eq!(starts[..5], [51, 61, 71, 81, 91]);
    assert_eq!(starts[5], 1, "{starts:?}");
    assert!(rig.booked(&near) && rig.booked(&low));
    assert_eq!(growth_floor(&rig.db_path), None);
    assert_eq!(rig.marker(), 90);
}

/// C8: the re-check at the end of a first scan meets a height no endpoint
/// serves: the marker goes below it and the floor is cleared. The headers
/// the next scan starts from must not be pruned. (Served, they are.)
#[test]
fn x69e_c8_no_prune_while_an_unserved_height_caps_the_marker() {
    for (unserved, marker, prunes) in [(true, 29, 0), (false, 40, 1)] {
        let fp = third_party_tx();
        let mut rig = Rig::new("x69e-c8", 12, &fp, None, false, true);
        let wallet = BookWallet::new(&rig, false);
        let coin = pay_tx(&PAYEE, 0xC8);
        let spend = spend_of(&coin);
        rig.txs(&[(5, &coin, false), (30, &spend, unserved)]);

        rig.rt.startup(&wallet).expect("the startup completes");
        assert_eq!(rig.scan_starts(), vec![1, 1], "the pass, its re-check");
        assert_eq!(growth_floor(&rig.db_path), None);
        assert_eq!(rig.marker(), marker);
        let got = rig.side.x69e.prunes.load(Ordering::SeqCst);
        assert_eq!(got, prunes, "unserved {unserved}");
    }
}

/// A settled marker at 90 with a re-check owed from 50, in 10-block batches.
fn f2_rig(tag: &str) -> Rig {
    let shape = Shape {
        len: 90,
        stored: 90,
        tip: 90,
        step: 10,
        floor: Some(50),
        ..Shape::default()
    };
    Rig::build(tag, 12, &third_party_tx(), Some(90), true, true, shape)
}

/// F2: the batch that reaches the range's top is capped, not done: the
/// session's later passes still deliver. The re-check asks on until `done`.
/// A coin they book is a gain like any other: the range goes once more and
/// finds its spend. Before, the session was left at block 90.
#[test]
fn x69e_f2_the_recheck_drains_the_sessions_later_passes() {
    let mut rig = f2_rig("x69e-f2");
    let wallet = BookWallet::new(&rig, false);
    let coin = pay_tx(&PAYEE, 0xF2);
    let spend = spend_of(&coin);
    let later = pay_tx(&PAYEE, 0xF3);
    rig.txs(&[(75, &spend, false)]);
    *rig.side.x69e.late.lock().unwrap() = VecDeque::from([(55, coin.clone()), (60, later.clone())]);

    rig.rt.pump(&wallet).expect("the round completes");
    assert_eq!(
        rig.scan_starts(),
        vec![51, 61, 71, 81, 91, 91, 51, 61, 71, 81],
        "drained to done, then once more with the coins"
    );
    assert!(rig.booked(&coin) && rig.booked(&later) && rig.booked(&spend));
    assert_eq!(rig.unspent(), 1);
    assert_eq!(rig.marker(), 90);
    assert_eq!(growth_floor(&rig.db_path), None);
}

/// F2: a cut right after a later pass booked a coin. The cursor stood one
/// batch behind the top (80), past the coin's spend at 75: it must not
/// stand for it.
#[test]
fn x69e_f2_a_cut_after_a_late_coin_rechecks_from_the_floor() {
    let mut rig = f2_rig("x69e-f2-cut");
    let wallet = BookWallet::new(&rig, false);
    let coin = pay_tx(&PAYEE, 0xF4);
    let spend = spend_of(&coin);
    let later = pay_tx(&PAYEE, 0xF5);
    rig.txs(&[(75, &spend, false)]);
    *rig.side.x69e.late.lock().unwrap() = VecDeque::from([(55, coin.clone()), (60, later)]);

    rig.side.fail_on_ask.store(6, Ordering::SeqCst);
    assert!(
        rig.rt.pump(&wallet).is_err(),
        "cut after the first late batch"
    );
    assert!(rig.booked(&coin));
    assert_eq!(growth_floor(&rig.db_path), Some(50));
    assert_eq!(rig.setting("scan_recheck_through"), None, "the cursor");

    rig.side.fail_on_ask.store(0, Ordering::SeqCst);
    rig.rt.pump(&wallet).expect("the next round completes");
    assert!(rig.booked(&spend), "the spend is found");
    assert_eq!(growth_floor(&rig.db_path), None);
}

/// F2: a session that never says `done` ends at the first batch with no new
/// block and no event (no endless loop), and a cut while it drains never
/// reads as a finished re-check.
#[test]
fn x69e_f2_a_session_that_never_says_done_ends() {
    let mut rig = f2_rig("x69e-f2-idle");
    let wallet = BookWallet::new(&rig, false);
    rig.side.x69e.never_done.store(true, Ordering::SeqCst);
    *rig.side.x69e.late.lock().unwrap() = VecDeque::from([(60, third_party_tx())]);

    rig.side.fail_on_ask.store(6, Ordering::SeqCst);
    assert!(rig.rt.pump(&wallet).is_err(), "cut while it drains");
    assert_eq!(growth_floor(&rig.db_path), Some(50));
    assert_eq!(rig.setting("scan_recheck_through").as_deref(), Some("80"));

    rig.side.fail_on_ask.store(0, Ordering::SeqCst);
    rig.rt.pump(&wallet).expect("the next round completes");
    assert_eq!(
        rig.scan_starts(),
        vec![51, 61, 71, 81, 91, 91, 81, 91],
        "resumed at the cursor, ended at the idle batch"
    );
    assert_eq!(growth_floor(&rig.db_path), None);
    assert_eq!(rig.marker(), 90);
}

/// F2: a re-check whose range ends below the tip (a start resumes it before
/// the main pass) leaves its session at the range's top: the main pass
/// reads the rest once, not twice.
#[test]
fn x69e_f2_a_recheck_below_the_tip_ends_at_its_top() {
    let mut rig = f2_rig("x69e-f2-below");
    rig.set("scanned_height", "60");
    let wallet = BookWallet::new(&rig, false);

    rig.rt.startup(&wallet).expect("the startup completes");
    assert_eq!(rig.scan_starts(), vec![51, 61, 71, 81]);
    assert_eq!(growth_floor(&rig.db_path), None);
    assert_eq!(rig.marker(), 90);
}

/// P6-X157: the generator point's compressed key, a real secp256k1 key, so
/// the coin pays its true hash160.
const KEY_PK: [u8; 33] = [
    0x02, 0x79, 0xBE, 0x66, 0x7E, 0xF9, 0xDC, 0xBB, 0xAC, 0x55, 0xA0, 0x62, 0x95, 0xCE, 0x87, 0x0B,
    0x07, 0x02, 0x9B, 0xFC, 0xDB, 0x2D, 0xCE, 0x28, 0xD9, 0x59, 0xF2, 0x81, 0x5B, 0x16, 0xF8, 0x17,
    0x98,
];

/// P6-X157 (option C, 12-01): a coin at 5 and its spend at 8 with no
/// change, both in the first in-flight span (blocks 1..=10, asked with the
/// watch read before the coin was booked, so the coin's outpoint is not in
/// it). The spend pays none of our addresses; what a peer can match it by
/// is the coin's pubkey in its scriptSig, which the split puts in the
/// filters (on the other peer than the hash160). So the main pass books the
/// coin, then its spend, and the balance it leaves is the final one: a
/// re-check of the coin's range adds nothing. Before the card the spend was
/// found only by the re-check ("Checking for spent coins"): the scan showed
/// the coin's balance, then took it away.
#[test]
fn x157_a_pubkey_spend_in_the_coins_span_is_booked_by_the_main_pass() {
    for startup in [true, false] {
        let fp = third_party_tx();
        let shape = Shape {
            step: 10,
            ..Shape::default()
        };
        let mut rig = Rig::build("x157-pk", 12, &fp, None, false, true, shape);
        let wallet = BookWallet::new(&rig, false);
        let key_h = Hash160::from_stored(hash160(&KEY_PK));
        rig.ledger_conn(|c| {
            c.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 2, ?1)",
                rusqlite::params![Address::p2pkh(key_h).display(&Params::REGTEST)],
            )
            .unwrap()
        });
        wallet.hashes.lock().unwrap().push(key_h);
        *wallet.pubkeys.lock().unwrap() = vec![KEY_PK.to_vec()];
        let coin = pay_tx(&key_h, 0x57);
        let mut spend = spend_of(&coin);
        // A P2PKH scriptSig: <71-byte signature> <33-byte pubkey>.
        spend.inputs[0].script_sig = [&[0x47][..], &[0x30; 71], &[0x21], &KEY_PK].concat();
        rig.txs(&[(5, &coin, false), (8, &spend, false)]);
        // The product's coin read: the coin stays watched after its spend
        // (not Final), so the booked coin is a watch gain and its range
        // gets the "checking for spent coins" re-check.
        wallet.product_outpoints.store(true, Ordering::SeqCst);
        rig.side.x69e.filters.store(true, Ordering::SeqCst);
        *rig.side.x69e.ledger.lock().unwrap() = Some(rig.ledger_path.clone());

        match startup {
            true => rig.rt.startup(&wallet),
            false => rig.rt.pump(&wallet),
        }
        .expect("the scan completes");

        let starts = rig.scan_starts();
        assert_eq!(
            starts[..4],
            [1, 11, 21, 31],
            "startup {startup}: the main pass"
        );
        assert_eq!(
            starts[4..],
            [1, 11, 21, 31],
            "startup {startup}: the coin's range is re-checked"
        );
        assert!(rig.booked(&coin), "startup {startup}");
        assert!(rig.booked(&spend), "startup {startup}: the spend is booked");
        let end = book_state(&rig.ledger_path);
        assert_eq!(end, (0, 2), "startup {startup}: the coin is spent");
        assert_eq!(
            *rig.side.x69e.at_recheck.lock().unwrap(),
            Some(end),
            "startup {startup}: when the main pass was done its balance and txs were already \
             the final ones; the re-check found nothing new"
        );
        assert_eq!(growth_floor(&rig.db_path), None, "startup {startup}");
        assert_eq!(rig.marker(), 40, "startup {startup}");
    }
}
