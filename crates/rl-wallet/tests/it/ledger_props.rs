//! Ledger property tests (P3-B1-2; PLAN §6.3/§6.4).
//!
//! Random event sequences (proptest) over a small wallet world; after every
//! event the invariants hold:
//!   * balances equal the sums of unspent coins by category (§6.4);
//!   * total coin value is conserved — nothing counted twice, nothing lost
//!     (a coin is never spent twice and never vanishes);
//!   * only PLAN §6.3 state transitions occur — illegal events are rejected
//!     with no side effect;
//!   * a tx that reached Final never regresses except through a reorg whose
//!     fork is below it.
//!
//! Plus directed tests: instant-lock accounting, future-lock / coinbase
//! maturity buckets, conflict/drop legality, and a reorg followed by
//! re-mining returning to the same state.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use proptest::prelude::*;
use rl_primitives::address::Address;
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{COINBASE_MATURITY, Ledger, LedgerError, LedgerEvent, TxStatus};

const NET: Params = Params::MAINNET;
/// Type-7 maturity trigger of the future tx in the world (blocks).
const FUTURE_MATURITY: i64 = 2;

// ── fixtures ──────────────────────────────────────────────────────────────

fn ext_hash() -> [u8; 20] {
    [3; 20]
}
fn chg_hash() -> [u8; 20] {
    [4; 20]
}
fn friend_hash() -> [u8; 20] {
    [5; 20]
}

fn p2pkh_script(h: [u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(&h);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

fn p2pkh_addr(h: [u8; 20]) -> String {
    Address::p2pkh(Hash160::from_stored(h)).display(&NET)
}

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("rl-ledger-props-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn foreign_input(h: u8) -> TxIn {
    TxIn {
        prev_out: OutPoint {
            txid: Txid::from_stored([h; 32]),
            vout: 0,
        },
        script_sig: Vec::new(),
        sequence: 0xffff_ffff,
    }
}

fn input_to(txid: Txid, vout: u32) -> TxIn {
    TxIn {
        prev_out: OutPoint { txid, vout },
        script_sig: Vec::new(),
        sequence: 0xffff_ffff,
    }
}

fn out_p2pkh(h: [u8; 20], value: u64) -> TxOut {
    TxOut {
        script: p2pkh_script(h),
        value,
    }
}

fn plain_tx(inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs,
        outputs,
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A type-7 future payload: lock output 0 after [`FUTURE_MATURITY`] blocks
/// (lock_time disabled with -1).
fn future_payload() -> Vec<u8> {
    let f = FutureTx {
        version: 1,
        maturity: FUTURE_MATURITY as i32,
        lock_time: -1,
        lock_output_index: 0,
        fee: 1,
        updatable_by_destination: false,
        ex_chain_type: 0,
        external_payout_script: Vec::new(),
        external_txid: Txid::from_stored([0; 32]),
        external_confirmations: 0,
        inputs_hash: Hash256::of(&[0; 32]),
    };
    let mut e = Encoder::new();
    f.encode(&mut e).unwrap();
    e.finish()
}

/// Asset-transfer script paying our external address: the 25-byte P2PKH
/// prefix plus the real CAssetTransfer suffix from the corpus vector
/// (test-vectors/assets/asset_transfer.json, vout 0 — captured from Core).
fn asset_script_for(h: [u8; 20]) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-vectors/assets/asset_transfer.json");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let hex = json["parsed"]["vout"][0]["script_pub_key"]
        .as_str()
        .unwrap();
    let vscript: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    assert!(
        vscript.len() > 31 && vscript[25] == 0xBC,
        "corpus vector must be an asset script"
    );
    let mut s = p2pkh_script(h);
    s.extend_from_slice(&vscript[25..]);
    s
}

// ── the world ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Normal,
    Coinbase,
    FutureLock,
    Asset,
}

struct World {
    ledger: Ledger,
    txs: Vec<RawTx>,
    /// base coin slots: (tx slot, vout) — Spend/Freeze ops index into this.
    coin_slots: Vec<(usize, u32)>,
    kind: HashMap<(Txid, u32), Kind>,
    own_change: HashMap<(Txid, u32), bool>,
    /// txid → height it reached Final at.
    final_heights: HashMap<Txid, u64>,
    /// txid → fork height of the reorg that demoted it from Final.
    demoted: HashMap<Txid, u64>,
    seed: u64,
}

impl World {
    fn new() -> Self {
        let dir = temp_dir("w");
        let ledger = Ledger::create(dir.join("wallet.sqlite"), NET).unwrap();
        let conn = ledger.db().conn();
        for (idx, addr) in [p2pkh_addr(ext_hash()), p2pkh_addr(chg_hash())]
            .into_iter()
            .enumerate()
        {
            conn.execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, ?1, 0, ?2)",
                rusqlite::params![idx as i64, addr],
            )
            .unwrap();
        }

        // A: incoming 5000 to ext.
        let a = plain_tx(vec![foreign_input(0xa1)], vec![out_p2pkh(ext_hash(), 5000)]);
        // C: incoming 3000 to ext.
        let c = plain_tx(vec![foreign_input(0xc1)], vec![out_p2pkh(ext_hash(), 3000)]);
        // E: coinbase (type 5) paying ext 10000.
        let e = RawTx {
            version: 2,
            tx_type: 5,
            inputs: vec![foreign_input(0xe1)],
            outputs: vec![out_p2pkh(ext_hash(), 10000)],
            nlocktime: 0,
            extra_payload: Vec::new(),
        };
        // F: type-7 future — output 0 (2000) locked by maturity 2,
        // output 1 (100) a normal change-ish output. version 3 is required:
        // the extra payload only exists (and re-encodes) when version == 3.
        let f = RawTx {
            version: 3,
            tx_type: 7,
            inputs: vec![foreign_input(0xf1)],
            outputs: vec![out_p2pkh(ext_hash(), 2000), out_p2pkh(chg_hash(), 100)],
            nlocktime: 0,
            extra_payload: future_payload(),
        };
        // G: asset transfer paying ext (0 RTM — assets are never RTM).
        let g = plain_tx(
            vec![foreign_input(0x71)],
            vec![TxOut {
                script: asset_script_for(ext_hash()),
                value: 0,
            }],
        );

        let mut w = World {
            ledger,
            txs: vec![a.clone(), c.clone(), e.clone(), f.clone(), g.clone()],
            coin_slots: vec![(0, 0), (1, 0), (2, 0), (3, 0), (4, 0)],
            kind: HashMap::new(),
            own_change: HashMap::new(),
            final_heights: HashMap::new(),
            demoted: HashMap::new(),
            seed: 0x5eed,
        };
        for (t, k) in [
            (a.txid(), Kind::Normal),
            (c.txid(), Kind::Normal),
            (e.txid(), Kind::Coinbase),
            (f.txid(), Kind::FutureLock),
            (g.txid(), Kind::Asset),
        ] {
            w.kind.insert((t, 0), k);
        }
        w.kind.insert((f.txid(), 1), Kind::Normal);
        w
    }

    fn tip(&self) -> u64 {
        self.ledger.chain().tip_height.unwrap_or(0)
    }

    fn tx(&self, i: usize) -> Option<&RawTx> {
        self.txs.get(i)
    }

    fn txid(&self, i: usize) -> Option<Txid> {
        self.tx(i).map(|t| t.txid())
    }

    /// Build a spend of base coin `slot` (fee 10, change 100); None when the
    /// coin is unknown, already spent, an asset, or too small.
    fn build_spend(&mut self, slot: usize) -> Option<RawTx> {
        let &(ti, vout) = self.coin_slots.get(slot)?;
        let txid = self.txid(ti)?;
        let row = self
            .ledger
            .utxos()
            .unwrap()
            .into_iter()
            .find(|r| r.txid == txid && r.vout == vout)?;
        if row.spent_by.is_some() {
            return None;
        }
        if matches!(self.kind.get(&(txid, vout)), Some(Kind::Asset)) {
            return None;
        }
        if row.amount_sat < 210 {
            return None;
        }
        self.seed = self.seed.wrapping_add(0x9e37);
        let amt = row.amount_sat;
        let spend = plain_tx(
            vec![input_to(txid, vout)],
            vec![
                out_p2pkh(friend_hash(), amt - 110),
                out_p2pkh(chg_hash(), 100),
            ],
        );
        let sid = spend.txid();
        self.kind.insert((sid, 1), Kind::Normal);
        // Our own change: the spend consumes one of our coins.
        self.own_change.insert((sid, 1), true);
        self.txs.push(spend.clone());
        Some(spend)
    }
}

fn seen(tx: &RawTx, peers: u32) -> LedgerEvent {
    LedgerEvent::SeenUnconfirmed {
        tx: tx.clone(),
        peers,
    }
}
fn mined(tx: &RawTx, height: u64) -> LedgerEvent {
    LedgerEvent::Mined {
        tx: tx.clone(),
        height,
        block_hash: Hash256::of(&height.to_be_bytes().repeat(4)[..32]),
    }
}
fn tip_ev(height: u64, pow: u64, cl: Option<u64>) -> LedgerEvent {
    LedgerEvent::Tip {
        height,
        pow_verified_through: pow,
        chainlocked_height: cl,
    }
}

// ── invariants ────────────────────────────────────────────────────────────

fn statuses(w: &World) -> HashMap<Txid, TxStatus> {
    w.txs
        .iter()
        .map(|t| t.txid())
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(|id| w.ledger.status_of(&id).unwrap().map(|s| (id, s)))
        .collect()
}

/// PLAN §6.3 edges: where each state may legally move (itself included).
fn legal_to(from: TxStatus) -> &'static [TxStatus] {
    match from {
        TxStatus::Unverified => &[
            TxStatus::Unverified,
            TxStatus::Pending,
            TxStatus::Confirmed,
            TxStatus::Conflicted,
            TxStatus::Dropped,
        ],
        TxStatus::Pending => &[
            TxStatus::Pending,
            TxStatus::Instant,
            TxStatus::Confirmed,
            TxStatus::Conflicted,
            TxStatus::Dropped,
        ],
        TxStatus::Instant => &[
            TxStatus::Instant,
            TxStatus::Confirmed,
            TxStatus::Conflicted,
            TxStatus::Dropped,
        ],
        TxStatus::Confirmed => &[TxStatus::Confirmed, TxStatus::Final, TxStatus::Pending],
        TxStatus::Final => &[TxStatus::Final, TxStatus::Pending],
        // P6-X79 review C1: a Conflicted tx that a block then holds (a reorg
        // mined it after all) is Confirmed — the chain is the proof.
        TxStatus::Conflicted => &[TxStatus::Conflicted, TxStatus::Confirmed],
        TxStatus::Dropped => &[TxStatus::Dropped],
    }
}

/// Balances equal the sums of unspent coins by category (§6.4) — recomputed
/// here independently from the stored rows.
fn check_balances(w: &World) {
    let rows = w.ledger.utxos().unwrap();
    let tip = w.ledger.chain().tip_height;
    let (mut avail, mut pend, mut inst, mut locked) = (0u64, 0u64, 0u64, 0u64);
    let mut maturing = 0u64;
    for r in &rows {
        if r.spent_by.is_some() {
            continue;
        }
        let kind = *w.kind.get(&(r.txid, r.vout)).unwrap_or_else(|| {
            panic!(
                "coin {:?}:{} not tracked by the world model",
                r.txid, r.vout
            )
        });
        let oc = w
            .own_change
            .get(&(r.txid, r.vout))
            .copied()
            .unwrap_or(false);
        match r.height {
            None => match r.status {
                TxStatus::Instant => {
                    avail += r.amount_sat;
                    if !oc {
                        inst += r.amount_sat;
                    }
                }
                TxStatus::Pending => {
                    if oc {
                        avail += r.amount_sat;
                    } else {
                        pend += r.amount_sat;
                    }
                }
                // Unverified: one peer's word — counts nowhere (Fable F17).
                _ => {}
            },
            Some(h) => {
                // P6-X36: spendable at 101 confirmations (Core's wallet
                // rule), one block past consensus maturity.
                if matches!(kind, Kind::Coinbase)
                    && tip.is_none_or(|t| t.saturating_sub(h) + 1 < COINBASE_MATURITY + 1)
                {
                    locked += r.amount_sat;
                    maturing += r.amount_sat;
                    continue;
                }
                if matches!(kind, Kind::FutureLock)
                    && tip.is_none_or(|t| t.saturating_sub(h) + 1 < FUTURE_MATURITY as u64)
                {
                    locked += r.amount_sat;
                    continue;
                }
                match r.status {
                    TxStatus::Confirmed | TxStatus::Final => avail += r.amount_sat,
                    TxStatus::Instant => {
                        avail += r.amount_sat;
                        inst += r.amount_sat;
                    }
                    TxStatus::Pending => {
                        if oc {
                            avail += r.amount_sat;
                        } else {
                            pend += r.amount_sat;
                        }
                    }
                    // Unverified: one peer's word — counts nowhere
                    // (Fable F17). Conflicted/Dropped: terminal.
                    TxStatus::Unverified | TxStatus::Conflicted | TxStatus::Dropped => {}
                }
            }
        }
    }
    let b = w.ledger.balances().unwrap();
    assert_eq!(b.available, avail, "available mismatch");
    assert_eq!(b.pending, pend, "pending mismatch");
    assert_eq!(b.instant, inst, "instant mismatch");
    assert_eq!(b.locked, locked, "locked mismatch");
    assert_eq!(b.maturing, maturing, "maturing mismatch");
    assert!(
        b.instant <= b.available,
        "instant must be a subtotal of available"
    );
}

/// Total coin value is conserved: every sat sits in exactly one of
/// Available / Pending / Locked / spent / terminal-unspent. Catches a coin
/// being counted twice (double spend surfacing in balances) or vanishing.
fn check_conservation(w: &World) {
    let rows = w.ledger.utxos().unwrap();
    let b = w.ledger.balances().unwrap();
    let total: u64 = rows.iter().map(|r| r.amount_sat).sum();
    let spent: u64 = rows
        .iter()
        .filter(|r| r.spent_by.is_some())
        .map(|r| r.amount_sat)
        .sum();
    let terminal: u64 = rows
        .iter()
        .filter(|r| {
            r.spent_by.is_none() && matches!(r.status, TxStatus::Conflicted | TxStatus::Dropped)
        })
        .map(|r| r.amount_sat)
        .sum();
    // Unverified coins count in no balance bucket (Fable F17) but their
    // value still exists: they get their own conservation term.
    let unverified: u64 = rows
        .iter()
        .filter(|r| r.spent_by.is_none() && r.status == TxStatus::Unverified)
        .map(|r| r.amount_sat)
        .sum();
    assert_eq!(
        total,
        b.available + b.pending + b.locked + spent + terminal + unverified,
        "coin value lost or double-counted"
    );
}

/// A tx that was Final may only leave Final via a reorg whose fork is below
/// its final height. After that demotion the tx walks back through Pending
/// (re-mined → Confirmed, or re-locked → Instant, …), so any non-Final,
/// non-Unverified state is legal while a demotion marker covers it; once it
/// re-finalizes, `refresh_final` records the new height and drops the marker.
fn check_final(w: &World) {
    let now = statuses(w);
    for (txid, h) in &w.final_heights {
        match now.get(txid).copied() {
            None | Some(TxStatus::Final) => {}
            Some(TxStatus::Unverified) => {
                panic!("final tx {:?} moved to Unverified", txid)
            }
            Some(
                s @ (TxStatus::Pending
                | TxStatus::Instant
                | TxStatus::Confirmed
                | TxStatus::Conflicted
                | TxStatus::Dropped),
            ) => {
                let f = w.demoted.get(txid).copied().unwrap_or_else(|| {
                    panic!("final tx {:?} regressed to {s:?} without a reorg", txid)
                });
                assert!(f < *h, "reorg fork {f} is not below final height {h}");
            }
        }
    }
}

fn refresh_final(w: &mut World) {
    let now = statuses(w);
    for (txid, s) in &now {
        if *s == TxStatus::Final {
            let h = w
                .ledger
                .db()
                .conn()
                .query_row(
                    "SELECT height FROM transactions WHERE txid = ?1",
                    rusqlite::params![txid.as_bytes().to_vec()],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
                .and_then(|h| (h > 0).then_some(h as u64))
                .unwrap_or(0);
            w.final_heights.insert(*txid, h);
            w.demoted.remove(txid); // re-finalized: old demotion no longer applies
        }
    }
}

// ── random driver ─────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
enum Op {
    Seen(u8, u8),     // tx slot 0..5, extra peers 0..2
    Own(u8),          // tx slot
    Mine(u8),         // tx slot, at tip+1
    Tip(u8),          // advance 0..2
    Reorg(u8),        // fork = tip - min(v, tip)
    Lock(u8),         // tx slot
    Conflict(u8, u8), // victim slot, by slot
    Drop(u8),         // tx slot
    Spend(u8),        // base coin slot 0..4
    Freeze(u8, bool), // base coin slot, on/off
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..5u8, 0..3u8).prop_map(|(t, p)| Op::Seen(t, p)),
        (0..5u8).prop_map(Op::Own),
        (0..5u8).prop_map(Op::Mine),
        (0..3u8).prop_map(Op::Tip),
        (0..5u8).prop_map(Op::Reorg),
        (0..5u8).prop_map(Op::Lock),
        (0..5u8, 0..5u8).prop_map(|(a, b)| Op::Conflict(a, b)),
        (0..5u8).prop_map(Op::Drop),
        (0..5u8).prop_map(Op::Spend),
        (0..5u8, any::<bool>()).prop_map(|(c, on)| Op::Freeze(c, on)),
    ]
}

fn apply_or_reject(ledger: &mut Ledger, ev: LedgerEvent) {
    if let Err(e) = ledger.apply(&ev) {
        match e {
            LedgerError::InvalidTransition { .. } | LedgerError::UnknownTx(_) => {}
            other => panic!("unexpected ledger error: {other:?}"),
        }
    }
}

fn run(seq: &[Op]) {
    let mut w = World::new();
    for &op in seq {
        let before = statuses(&w);
        // A reorg demotes Final txs above its fork — remember which ones so
        // check_final can distinguish legal rollback from a regression.
        let reorg_demotions = match op {
            Op::Reorg(v) => {
                let back = (v as u64).min(w.tip());
                let fork = w.tip() - back;
                let pre: Vec<Txid> = w
                    .ledger
                    .db()
                    .conn()
                    .prepare("SELECT txid FROM transactions WHERE status = 'Final' AND height > ?1")
                    .unwrap()
                    .query_map(rusqlite::params![fork as i64], |r| {
                        let b: Vec<u8> = r.get(0)?;
                        Ok(Txid::from_stored(b.try_into().unwrap()))
                    })
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                apply_or_reject(&mut w.ledger, LedgerEvent::Reorg { fork_height: fork });
                Some((fork, pre))
            }
            _ => None,
        };
        match op {
            Op::Seen(i, p) => {
                if let Some(tx) = w.tx(i as usize).cloned() {
                    apply_or_reject(&mut w.ledger, seen(&tx, p as u32 + 1))
                }
            }
            Op::Own(i) => {
                if let Some(tx) = w.tx(i as usize).cloned() {
                    apply_or_reject(&mut w.ledger, LedgerEvent::OwnBroadcast { tx })
                }
            }
            Op::Mine(i) => {
                if let Some(tx) = w.tx(i as usize).cloned() {
                    let h = w.tip() + 1;
                    apply_or_reject(&mut w.ledger, mined(&tx, h))
                }
            }
            Op::Tip(v) => {
                let h = w.tip() + (v as u64);
                apply_or_reject(&mut w.ledger, tip_ev(h, h, (v == 2).then_some(h)));
            }
            Op::Reorg(_) => { /* handled above */ }
            Op::Lock(i) => {
                if let Some(id) = w.txid(i as usize) {
                    apply_or_reject(&mut w.ledger, LedgerEvent::InstantLocked { txid: id })
                }
            }
            Op::Conflict(a, b) => {
                if a != b
                    && let (Some(id), Some(by)) = (w.txid(a as usize), w.txid(b as usize))
                {
                    apply_or_reject(&mut w.ledger, LedgerEvent::Conflict { txid: id, by })
                }
            }
            Op::Drop(i) => {
                if let Some(id) = w.txid(i as usize) {
                    apply_or_reject(&mut w.ledger, LedgerEvent::Dropped { txid: id })
                }
            }
            Op::Spend(i) => {
                if let Some(spend) = w.build_spend(i as usize) {
                    apply_or_reject(&mut w.ledger, seen(&spend, 2))
                }
            }
            Op::Freeze(i, on) => {
                let Some((ti, vout)) = w.coin_slots.get(i as usize) else {
                    continue;
                };
                let Some(id) = w.txid(*ti) else { continue };
                match if on {
                    w.ledger.freeze_coin(&id, *vout)
                } else {
                    w.ledger.unfreeze_coin(&id, *vout)
                } {
                    Ok(()) => {}
                    Err(LedgerError::UnknownCoin(_)) => {}
                    Err(e) => panic!("freeze failed: {e:?}"),
                }
            }
        }
        if let Some((fork, pre)) = reorg_demotions {
            for id in pre {
                w.demoted.insert(id, fork);
            }
        }
        refresh_final(&mut w);
        check_balances(&w);
        check_conservation(&w);
        let after = statuses(&w);
        for (txid, from) in &before {
            if let Some(&to) = after.get(txid)
                && *from != to
            {
                assert!(
                    legal_to(*from).contains(&to),
                    "illegal transition {from:?} -> {to:?}"
                );
            }
        }
        check_final(&w);
    }
}

proptest! {
    #[test]
    fn random_event_sequences_hold_all_invariants(
        seq in prop::collection::vec(op(), 0..40)
    ) {
        run(&seq);
    }
}

// ── directed tests ────────────────────────────────────────────────────────

#[test]
fn instant_lock_counts_in_available_then_mines() {
    let mut w = World::new();
    let a = w.txs[0].clone();
    w.ledger.apply(&seen(&a, 2)).unwrap();
    assert_eq!(
        w.ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Pending)
    );

    w.ledger
        .apply(&LedgerEvent::InstantLocked { txid: a.txid() })
        .unwrap();
    assert_eq!(
        w.ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Instant)
    );
    let b = w.ledger.balances().unwrap();
    assert_eq!(
        (b.available, b.instant),
        (5000, 5000),
        "instant sits inside available"
    );

    // Mined: Instant → Confirmed, instant subtotal clears.
    w.ledger.apply(&mined(&a, 5)).unwrap();
    w.ledger.apply(&tip_ev(5, 5, None)).unwrap();
    let b = w.ledger.balances().unwrap();
    assert_eq!((b.available, b.instant), (5000, 0));
    check_balances(&w);
}

#[test]
fn lock_and_conflict_reject_illegal_states() {
    let mut w = World::new();
    let a = w.txs[0].clone();
    let c = w.txs[1].clone();

    // No tx at all → UnknownTx.
    let unknown = Txid::from_stored([7; 32]);
    assert!(matches!(
        w.ledger
            .apply(&LedgerEvent::InstantLocked { txid: unknown }),
        Err(LedgerError::UnknownTx(_))
    ));

    // Unverified (one peer) cannot lock — only Pending can.
    w.ledger.apply(&seen(&a, 1)).unwrap();
    assert!(matches!(
        w.ledger
            .apply(&LedgerEvent::InstantLocked { txid: a.txid() }),
        Err(LedgerError::InvalidTransition {
            from: TxStatus::Unverified,
            ..
        })
    ));

    // Pending can lock.
    w.ledger.apply(&seen(&a, 3)).unwrap(); // 2nd peer: Unverified → Pending
    w.ledger
        .apply(&LedgerEvent::InstantLocked { txid: a.txid() })
        .unwrap();

    // A Final tx cannot be conflicted.
    w.ledger.apply(&mined(&a, 5)).unwrap();
    w.ledger.apply(&tip_ev(11, 11, None)).unwrap();
    assert_eq!(
        w.ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Final)
    );
    assert!(matches!(
        w.ledger.apply(&LedgerEvent::Conflict {
            txid: a.txid(),
            by: c.txid()
        }),
        Err(LedgerError::InvalidTransition {
            from: TxStatus::Final,
            ..
        })
    ));

    // A conflicled tx is terminal: dropping it is rejected, balances ignore it.
    w.ledger.apply(&seen(&c, 2)).unwrap();
    w.ledger
        .apply(&LedgerEvent::Conflict {
            txid: c.txid(),
            by: a.txid(),
        })
        .unwrap();
    assert_eq!(
        w.ledger.status_of(&c.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert!(matches!(
        w.ledger.apply(&LedgerEvent::Dropped { txid: c.txid() }),
        Err(LedgerError::InvalidTransition {
            from: TxStatus::Conflicted,
            ..
        })
    ));
    let b = w.ledger.balances().unwrap();
    assert_eq!(b.pending, 0, "conflicted coin counts nowhere");
}

#[test]
fn maturity_and_future_lock_fill_locked() {
    let mut w = World::new();
    let e = w.txs[2].clone(); // coinbase 10000
    let f = w.txs[3].clone(); // future: vout0 2000 locked (maturity 2), vout1 100

    w.ledger.apply(&mined(&e, 5)).unwrap();
    w.ledger.apply(&mined(&f, 5)).unwrap();
    w.ledger.apply(&tip_ev(100, 100, None)).unwrap();
    // 100-5+1 = 96 confirmations < 101 → E immature; tip+1-5 = 96 ≥ 2 → F0 free.
    let b = w.ledger.balances().unwrap();
    assert_eq!(b.locked, 10000, "immature coinbase is locked");
    assert_eq!(b.available, 2100, "future coin matured into available");

    assert_eq!(
        b.maturing, 10000,
        "the immature coinbase is the Maturing part"
    );

    w.ledger.apply(&tip_ev(104, 104, None)).unwrap();
    // P6-X36: 104-5+1 = 100 confirmations — consensus would allow the spend,
    // the wallet (Core's wallet rule) still waits one block.
    let b = w.ledger.balances().unwrap();
    assert_eq!((b.available, b.locked, b.maturing), (2100, 10000, 10000));

    w.ledger.apply(&tip_ev(105, 105, None)).unwrap();
    // 105-5+1 = 101 confirmations → E matures.
    let b = w.ledger.balances().unwrap();
    assert_eq!((b.available, b.locked, b.maturing), (12100, 0, 0));

    // Back to shallow: reorg below both coins re-locks the coinbase by
    // dropping confirmations — maturity recomputes from the new heights.
    w.ledger
        .apply(&LedgerEvent::Reorg { fork_height: 4 })
        .unwrap();
    assert_eq!(
        w.ledger.status_of(&e.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert_eq!(
        w.ledger.status_of(&f.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    // Both rolled back: unmined again → pending (not own change).
    let b = w.ledger.balances().unwrap();
    assert_eq!((b.available, b.locked, b.pending), (0, 0, 12100));
    check_balances(&w);
}

#[test]
fn reorg_then_remine_returns_to_same_state() {
    let mut w = World::new();
    let a = w.txs[0].clone();
    let c = w.txs[1].clone();

    w.ledger.apply(&seen(&a, 2)).unwrap();
    w.ledger.apply(&seen(&c, 2)).unwrap();
    w.ledger.apply(&mined(&a, 5)).unwrap();
    w.ledger.apply(&mined(&c, 6)).unwrap();
    w.ledger.apply(&tip_ev(12, 12, None)).unwrap();
    assert_eq!(
        w.ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Final)
    );
    assert_eq!(
        w.ledger.status_of(&c.txid()).unwrap(),
        Some(TxStatus::Final)
    );
    let before = w.ledger.balances().unwrap();
    let coins_before = w.ledger.utxos().unwrap();

    // Reorg below both: back to Pending, coins rolled back.
    w.ledger
        .apply(&LedgerEvent::Reorg { fork_height: 4 })
        .unwrap();
    assert_eq!(
        w.ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert_eq!(
        w.ledger.status_of(&c.txid()).unwrap(),
        Some(TxStatus::Pending)
    );

    // Re-mine the same branch and advance: identical end state.
    w.ledger.apply(&mined(&a, 5)).unwrap();
    w.ledger.apply(&mined(&c, 6)).unwrap();
    w.ledger.apply(&tip_ev(12, 12, None)).unwrap();
    let after = w.ledger.balances().unwrap();
    let coins_after = w.ledger.utxos().unwrap();
    assert_eq!(
        (after.available, after.pending, after.instant, after.locked),
        (
            before.available,
            before.pending,
            before.instant,
            before.locked
        ),
        "reorg + re-mine must restore balances"
    );
    let key = |v: &rl_wallet::ledger::UtxoView| (v.txid, v.vout, v.status, v.height);
    assert_eq!(
        coins_before.iter().map(key).collect::<Vec<_>>(),
        coins_after.iter().map(key).collect::<Vec<_>>(),
        "reorg + re-mine must restore coin rows"
    );
}

#[test]
fn double_spent_coin_counts_once() {
    let mut w = World::new();
    let a = w.txs[0].clone(); // 5000 to ext
    w.ledger.apply(&seen(&a, 2)).unwrap();
    w.ledger.apply(&mined(&a, 5)).unwrap();

    // Two different spenders for the same coin: the first mined wins.
    let s1 = w.build_spend(0).unwrap();
    let mut s2 = w.build_spend(0).unwrap();
    // Same inputs and amounts → identical txid; perturb s2's split so the
    // two spenders are distinct (still fee 10, same total).
    s2.outputs[0].value -= 10;
    s2.outputs[1].value += 10;
    // The perturbation changes s2's txid (txid covers content): track the
    // NEW coin in the world model.
    let sid2 = s2.txid();
    w.kind.insert((sid2, 1), Kind::Normal);
    w.own_change.insert((sid2, 1), true);
    assert_ne!(s1.txid(), s2.txid(), "two distinct spenders");
    assert_eq!(w.tip(), 0);
    w.ledger.apply(&seen(&s1, 2)).unwrap();
    w.ledger.apply(&seen(&s2, 2)).unwrap();
    w.ledger.apply(&mined(&s1, 6)).unwrap();
    w.ledger.apply(&tip_ev(6, 6, None)).unwrap();

    let rows = w.ledger.utxos().unwrap();
    let coin = rows
        .iter()
        .find(|r| r.txid == a.txid() && r.vout == 0)
        .unwrap();
    let (winner, _) = coin.spent_by.expect("coin is spent");
    assert_eq!(winner, s1.txid(), "first mined spend wins the coin");

    // s2 still unconfirmed; its change coin is not yet usable, and the
    // spent coin counts in no bucket.
    w.ledger
        .apply(&LedgerEvent::Conflict {
            txid: s2.txid(),
            by: s1.txid(),
        })
        .unwrap();
    let b = w.ledger.balances().unwrap();
    check_balances(&w);
    check_conservation(&w);
    assert_eq!(b.pending, 0);
    // s1's change (100, own change, unmined… actually mined at 6 with s1)
    assert!(b.available >= 100);
}
