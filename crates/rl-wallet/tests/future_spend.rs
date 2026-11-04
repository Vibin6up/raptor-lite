//! Futures spendability (P4-B1-F1): ONE rule for the balances and the
//! selectable list (Core `validateFutureCoin`, spec 05 §3.5) — a type-7 lock
//! output is spendable once confirmed and mature by EITHER trigger:
//! - block: `(tip + 1) - confirmed_height >= maturity` — the spend lands in
//!   the next block, so `tip + 1` is the spec's `spendHeight`; `-1` disables;
//! - time: `now - confirming_block_time >= lock_time`, with
//!   `now = min(wall clock, newest recorded header time)`; `-1` disables.
//!
//! The ledger learns header times through `Ledger::note_header_times` (the
//! SPV layer records verified headers; every CLI process re-reads the
//! persisted map from `settings`). The confirming block's header time then
//! lands in `transactions.time` at mining instead of the ingest wall clock,
//! so on regtest the wallet follows the mocked chain clock (`setmocktime`)
//! once a block with it is mined. Reorgs prune the abandoned branch's clock
//! and re-lock rolled-back coins.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::coinselect::Coin;
use rl_wallet::ledger::{FLAG_FUTURE_LOCKED, Ledger, LedgerEvent, future_mature};
use rusqlite::OptionalExtension;

const NET: Params = Params::MAINNET;

/// A 2021-style clock: far below this host's real wall clock, so
/// `min(wall, newest header time)` always picks the recorded header time in
/// these tests.
const T0: i64 = 1_614_369_600;
/// One RTM-ish amount; the scale is irrelevant to the rule.
const AMT: u64 = 1_000_000_000;

// ── fixtures (same shape as tests/ledger_core.rs) ──────────────────────────

fn ext_hash() -> [u8; 20] {
    [1; 20]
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
        std::env::temp_dir().join(format!("rl-future-spend-{tag}-{}-{ts}", std::process::id()));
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

fn out_p2pkh(h: [u8; 20], value: u64) -> TxOut {
    TxOut {
        script: p2pkh_script(h),
        value,
    }
}

/// A type-7 future tx: one foreign input, `outputs` as given, and a payload
/// locking `lock_vout` after `maturity` blocks / `lock_time` seconds.
/// `version: 3` is required — the extra payload only encodes on v3 (PLAN).
fn future_tx(maturity: i32, lock_time: i32, lock_vout: u16, outputs: Vec<TxOut>) -> RawTx {
    let f = FutureTx {
        version: 1,
        maturity,
        lock_time,
        lock_output_index: lock_vout,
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
    RawTx {
        version: 3,
        tx_type: 7,
        inputs: vec![foreign_input(0xcd)],
        outputs,
        nlocktime: 0,
        extra_payload: e.finish(),
    }
}

/// A coinbase tx (tx_type 5) paying our external address.
fn coinbase_tx(value: u64) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 5,
        inputs: vec![foreign_input(0xe0)],
        outputs: vec![out_p2pkh(ext_hash(), value)],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn normal_tx(value: u64) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![foreign_input(0xf0)],
        outputs: vec![out_p2pkh(ext_hash(), value)],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn block_hash(n: u8) -> Hash256 {
    Hash256::of(&[n; 32])
}

fn make_ledger(tag: &str) -> (PathBuf, Ledger) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    let ledger = Ledger::create(&path, NET).unwrap();
    let conn = ledger.db().conn();
    conn.execute(
        "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
        rusqlite::params![p2pkh_addr(ext_hash())],
    )
    .unwrap();
    (dir, ledger)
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
        block_hash: block_hash(height as u8),
    }
}
fn tip(height: u64) -> LedgerEvent {
    LedgerEvent::Tip {
        height,
        pow_verified_through: height,
        chainlocked_height: None,
    }
}
fn reorg(fork: u64) -> LedgerEvent {
    LedgerEvent::Reorg { fork_height: fork }
}

fn headers(ledger: &mut Ledger, rows: &[(u64, i64)]) {
    ledger.note_header_times(rows).unwrap();
}

/// These tests pin that the recorded header time — not the wall clock —
/// leads the time trigger, so the machine clock must be well past `T0`.
fn wall_is_past_t0() {
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        wall > T0 + 600,
        "test assumes a post-2021 wall clock, got {wall}"
    );
}

/// Locked: the whole amount sits in `locked`, nothing selectable anywhere.
fn assert_locked(ledger: &Ledger) {
    let b = ledger.balances().unwrap();
    let s = ledger.selectable_utxos().unwrap();
    assert_eq!(b.available, 0, "locked coin must not be available: {b:?}");
    assert_eq!(b.pending, 0, "locked coin must not be pending: {b:?}");
    assert_eq!(b.instant, 0, "{b:?}");
    assert_eq!(b.locked, AMT, "amount must sit in Locked: {b:?}");
    assert!(s.is_empty(), "no selectable coin while locked: {s:?}");
}

/// Matured: the whole amount is available AND exactly one selectable coin,
/// with the future-locked flag cleared in the handed-down view.
fn assert_spendable(ledger: &Ledger) {
    let b = ledger.balances().unwrap();
    assert_eq!(b.available, AMT, "matured coin must be available: {b:?}");
    assert_eq!(b.locked, 0, "matured coin must not stay locked: {b:?}");
    let s = ledger.selectable_utxos().unwrap();
    assert_eq!(s.len(), 1, "exactly one selectable coin: {s:?}");
    assert_eq!(s[0].amount_sat, AMT);
    assert_eq!(
        s[0].flags & FLAG_FUTURE_LOCKED,
        0,
        "handed-down view must have the flag cleared"
    );
}

// ── decision 4: the test matrix ────────────────────────────────────────────

#[test]
fn block_trigger_one_step_before_and_at_boundary() {
    let (_dir, mut ledger) = make_ledger("block");
    let tx = future_tx(3, -1, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    ledger.apply(&mined(&tx, 10)).unwrap();

    // tip 11: (11 + 1) − 10 = 2 < 3 → still locked
    ledger.apply(&tip(11)).unwrap();
    assert_locked(&ledger);

    // tip 12: (12 + 1) − 10 = 3 ≥ 3 → the spendHeight boundary; matured.
    // (The old `tip − h` check would call tip 13 — this pins the one-block
    // alignment with Core's `spendHeight − confirmedHeight`.)
    ledger.apply(&tip(12)).unwrap();
    assert_spendable(&ledger);
}

#[test]
fn time_trigger_follows_the_mocked_chain_clock() {
    wall_is_past_t0();
    let (_dir, mut ledger) = make_ledger("time");
    let tx = future_tx(-1, 600, 0, vec![out_p2pkh(ext_hash(), AMT)]);

    headers(&mut ledger, &[(10, T0)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(10)).unwrap();

    // `transactions.time` holds the confirming block's header time, not the
    // ingest wall clock.
    let stored: i64 = ledger
        .db()
        .conn()
        .query_row(
            "SELECT time FROM transactions WHERE txid = ?1",
            rusqlite::params![tx.txid().as_bytes().to_vec()],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(stored, T0, "block time must be recorded at mining");

    // now = min(wall, T0) = T0 → elapsed 0 < 600. Without the cap the wall
    // clock (≈ 1.8e8 s past T0) would fire the trigger instantly — this is
    // the pin.
    assert_locked(&ledger);

    headers(&mut ledger, &[(11, T0 + 599)]);
    assert_locked(&ledger); // elapsed 599 — one second short

    headers(&mut ledger, &[(12, T0 + 600)]);
    assert_spendable(&ledger); // elapsed 600 — boundary
}

#[test]
fn minus_one_disables_a_trigger() {
    // maturity = −1: a huge tip alone never matures a time-locked coin…
    let (_dir, mut ledger) = make_ledger("m-minus");
    let tx = future_tx(-1, 600, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    headers(&mut ledger, &[(10, T0)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(10_000)).unwrap();
    assert_locked(&ledger);
    // …until the time trigger fires.
    headers(&mut ledger, &[(11, T0 + 600)]);
    assert_spendable(&ledger);

    // lock_time = −1: a block-matured coin does not depend on any clock.
    let (_dir, mut ledger) = make_ledger("t-minus");
    let tx = future_tx(3, -1, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(11)).unwrap();
    assert_locked(&ledger);
    ledger.apply(&tip(12)).unwrap();
    assert_spendable(&ledger);
}

#[test]
fn both_triggers_disabled_never_spendable() {
    let (_dir, mut ledger) = make_ledger("both-minus");
    let tx = future_tx(-1, -1, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    headers(&mut ledger, &[(11, T0 + 100_000)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(10_000)).unwrap();
    // Core: canSpend stays false — both triggers off.
    assert_locked(&ledger);
}

#[test]
fn unconfirmed_future_never_selectable() {
    let (_dir, mut ledger) = make_ledger("unconfirmed");
    let tx = future_tx(-1, 0, 0, vec![out_p2pkh(ext_hash(), AMT)]);

    ledger.apply(&seen(&tx, 1)).unwrap();
    let b = ledger.balances().unwrap();
    assert_eq!((b.available, b.pending, b.locked), (0, 0, 0), "{b:?}");
    assert!(ledger.selectable_utxos().unwrap().is_empty());

    ledger.apply(&seen(&tx, 2)).unwrap();
    let b = ledger.balances().unwrap();
    assert_eq!((b.available, b.pending), (0, AMT), "pending only: {b:?}");
    assert!(
        ledger.selectable_utxos().unwrap().is_empty(),
        "pending is not spendable"
    );

    // Confirmed with lock_time = 0: elapsed ≥ 0 ⇒ mature at once.
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(10)).unwrap();
    assert_spendable(&ledger);
}

#[test]
fn reorg_of_the_confirming_block_re_locks() {
    let (_dir, mut ledger) = make_ledger("reorg-relock");
    let tx = future_tx(3, -1, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(12)).unwrap();
    assert_spendable(&ledger);

    // The confirming block (10) is above the fork → the coin rolls back to
    // Pending and the maturity recomputes from the shorter chain.
    ledger.apply(&reorg(9)).unwrap();
    let b = ledger.balances().unwrap();
    assert_eq!(
        (b.available, b.pending, b.locked),
        (0, AMT, 0),
        "rolled back: {b:?}"
    );
    assert!(
        ledger.selectable_utxos().unwrap().is_empty(),
        "reorg must re-lock"
    );

    // The branch re-mines the tx at 10 → matured again (idempotent re-mine).
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(12)).unwrap();
    assert_spendable(&ledger);
}

#[test]
fn reorg_prunes_the_abandoned_branchs_clock() {
    wall_is_past_t0();
    let (_dir, mut ledger) = make_ledger("reorg-clock");
    let tx = future_tx(-1, 600, 0, vec![out_p2pkh(ext_hash(), AMT)]);

    // Header 12 carries a mocked clock 600 s past the confirming block's.
    headers(&mut ledger, &[(10, T0), (12, T0 + 600)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(12)).unwrap();
    assert_spendable(&ledger);

    // Reorg away header 12: its clock must not keep `now` ahead of the new
    // chain — otherwise the time trigger would still read 600 s elapsed.
    ledger.apply(&reorg(11)).unwrap();
    assert_locked(&ledger);

    // The new branch crawls its clock: 300 s is still not enough…
    headers(&mut ledger, &[(11, T0 + 300)]);
    assert_locked(&ledger);
    // …until it reaches 600 s.
    headers(&mut ledger, &[(12, T0 + 600)]);
    ledger.apply(&tip(12)).unwrap();
    assert_spendable(&ledger);
}

#[test]
fn non_lock_outputs_of_a_future_are_spendable_at_once() {
    let (_dir, mut ledger) = make_ledger("non-lock");
    // vout 0 is a normal payout, vout 1 is the lock output.
    let tx = future_tx(
        3,
        -1,
        1,
        vec![out_p2pkh(ext_hash(), 500), out_p2pkh(ext_hash(), 700)],
    );
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(10)).unwrap();

    let s = ledger.selectable_utxos().unwrap();
    assert_eq!(s.len(), 1, "only the non-lock output: {s:?}");
    assert_eq!(s[0].amount_sat, 500);
    let b = ledger.balances().unwrap();
    assert_eq!((b.available, b.locked), (500, 700), "{b:?}");

    // Once the block trigger fires, BOTH outputs are selectable.
    ledger.apply(&tip(13)).unwrap();
    let s = ledger.selectable_utxos().unwrap();
    let amounts: Vec<u64> = s.iter().map(|c| c.amount_sat).collect();
    assert_eq!(amounts.len(), 2, "{s:?}");
    assert!(amounts.contains(&500) && amounts.contains(&700));
    let b = ledger.balances().unwrap();
    assert_eq!(b.available, 1200, "{b:?}");
}

#[test]
fn balances_and_selection_agree() {
    let (_dir, mut ledger) = make_ledger("agree");
    let mature = future_tx(-1, 0, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    let immature = future_tx(3, -1, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    let cb = coinbase_tx(1000);
    let norm = normal_tx(5000);

    for t in [&mature, &immature, &cb, &norm] {
        ledger.apply(&mined(t, 10)).unwrap();
    }
    ledger.apply(&tip(10)).unwrap();

    let b = ledger.balances().unwrap();
    assert_eq!(b.available, AMT + 5000, "mature future + normal: {b:?}");
    assert_eq!(b.locked, AMT + 1000, "immature future + coinbase: {b:?}");
    assert_eq!((b.pending, b.instant), (0, 0), "{b:?}");

    let s = ledger.selectable_utxos().unwrap();
    // `selectable_utxos` lists by state; `Coin::is_spendable` (the one rule)
    // then excludes any exclusion-flagged coin. What selection can actually
    // use must equal the Available balance: the matured future + normal.
    let spendable: Vec<u64> = s
        .iter()
        .filter(|c| Coin::from(*c).is_spendable())
        .map(|c| c.amount_sat)
        .collect();
    let mut sorted = spendable.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        vec![5000, AMT],
        "selection matches the balance: {s:?}"
    );
    for c in &s {
        let spendable = Coin::from(c).is_spendable();
        assert_eq!(
            spendable,
            c.amount_sat == AMT || c.amount_sat == 5000,
            "is_spendable agrees with the balance for {c:?}"
        );
    }
}

#[test]
fn maturity_state_persists_across_reopen() {
    wall_is_past_t0();
    let (dir, mut ledger) = make_ledger("persist");
    let tx = future_tx(-1, 600, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    headers(&mut ledger, &[(10, T0), (11, T0 + 600)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(11)).unwrap();
    assert_spendable(&ledger);

    drop(ledger);
    let reopened = Ledger::open(dir.join("wallet.sqlite"), NET).unwrap();
    assert_spendable(&reopened);
}

#[test]
fn future_mature_rule_table() {
    fn ftx(maturity: i32, lock_time: i32) -> FutureTx {
        FutureTx {
            version: 1,
            maturity,
            lock_time,
            lock_output_index: 0,
            fee: 1,
            updatable_by_destination: false,
            ex_chain_type: 0,
            external_payout_script: Vec::new(),
            external_txid: Txid::from_stored([0; 32]),
            external_confirmations: 0,
            inputs_hash: Hash256::of(&[0; 32]),
        }
    }

    /// One row of the table: (maturity, lock_time, tip, confirmed_time, now)
    /// → spendable?
    #[derive(Clone, Copy)]
    struct Case {
        maturity: i32,
        lock_time: i32,
        tip: Option<u64>,
        confirmed_time: Option<i64>,
        now: i64,
        spendable: bool,
    }

    let cases = [
        // Block trigger: (tip+1 − h) vs maturity, h = 10.
        Case {
            maturity: 3,
            lock_time: -1,
            tip: Some(12),
            confirmed_time: None,
            now: 0,
            spendable: true,
        }, // 3 ≥ 3 — boundary
        Case {
            maturity: 3,
            lock_time: -1,
            tip: Some(11),
            confirmed_time: None,
            now: 0,
            spendable: false,
        }, // 2 < 3 — one block before
        Case {
            maturity: 3,
            lock_time: -1,
            tip: None,
            confirmed_time: None,
            now: 0,
            spendable: false,
        }, // no tip
        // Time trigger: (now − ct) vs lock_time, ct = T0.
        Case {
            maturity: -1,
            lock_time: 600,
            tip: None,
            confirmed_time: Some(T0),
            now: T0 + 599,
            spendable: false,
        }, // one second short
        Case {
            maturity: -1,
            lock_time: 600,
            tip: None,
            confirmed_time: Some(T0),
            now: T0 + 600,
            spendable: true,
        }, // boundary
        Case {
            maturity: -1,
            lock_time: 600,
            tip: None,
            confirmed_time: Some(T0),
            now: T0,
            spendable: false,
        }, // not yet
        Case {
            maturity: -1,
            lock_time: 600,
            tip: None,
            confirmed_time: Some(T0 + 1000),
            now: T0,
            spendable: false,
        }, // now < ct → 0 elapsed
        Case {
            maturity: -1,
            lock_time: 600,
            tip: None,
            confirmed_time: None,
            now: T0 + 999_999,
            spendable: false,
        }, // no block time → off
        // Either trigger suffices.
        Case {
            maturity: 1,
            lock_time: 600,
            tip: Some(10),
            confirmed_time: Some(T0),
            now: T0,
            spendable: true,
        }, // (11−10) ≥ 1
        // Both disabled: never.
        Case {
            maturity: -1,
            lock_time: -1,
            tip: Some(1_000),
            confirmed_time: Some(T0),
            now: T0 + 1_000_000,
            spendable: false,
        },
        // Zero triggers: mature as soon as confirmed.
        Case {
            maturity: 0,
            lock_time: 0,
            tip: Some(10),
            confirmed_time: Some(T0),
            now: T0,
            spendable: true,
        },
    ];
    for (i, c) in cases.iter().enumerate() {
        let got = future_mature(
            &ftx(c.maturity, c.lock_time),
            10,
            c.tip,
            c.confirmed_time,
            c.now,
        );
        assert_eq!(
            c.spendable,
            got,
            "case {i} (m={maturity}, l={lock_time}, tip={tip:?}, ct={confirmed_time:?}, now={now})",
            maturity = c.maturity,
            lock_time = c.lock_time,
            tip = c.tip,
            confirmed_time = c.confirmed_time,
            now = c.now
        );
    }
}

// ── P4-B1-F2 (decision 3): restore, wall-clock headroom, bounded storage ──

#[test]
fn restore_matures_an_already_expired_lock_and_keeps_the_twin_locked() {
    wall_is_past_t0();
    let (_dir, mut ledger) = make_ledger("restore");
    // Two time-only futures confirmed in the same (mocked) block: one lock
    // has already run out by the newest recorded header time, the other's
    // has not.
    let mature = future_tx(-1, 600, 0, vec![out_p2pkh(ext_hash(), AMT)]);
    let twin = future_tx(-1, 800, 0, vec![out_p2pkh(ext_hash(), 250_000_000)]);

    // The wallet learns the confirming block's time before the `Mined`
    // (rl-core records the verified header first), then the tip crawls on.
    headers(&mut ledger, &[(10, T0)]);
    ledger.apply(&mined(&mature, 10)).unwrap();
    ledger.apply(&mined(&twin, 10)).unwrap();
    headers(&mut ledger, &[(12, T0 + 700)]);
    ledger.apply(&tip(12)).unwrap();

    // `transactions.time` holds the block's time, not the ingest wall clock.
    let stored: i64 = ledger
        .db()
        .conn()
        .query_row(
            "SELECT time FROM transactions WHERE txid = ?1",
            rusqlite::params![mature.txid().as_bytes().to_vec()],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(stored, T0, "restore must store the block time");

    // now = min(wall, T0 + 700) = T0 + 700 → the mature lock (600 s) is
    // spendable at once; the twin (800 s) is NOT — without the cap the wall
    // clock would unlock both, with the block time alone neither could fire.
    let b = ledger.balances().unwrap();
    assert_eq!(b.available, AMT, "expired lock spendable at once: {b:?}");
    assert_eq!(b.locked, 250_000_000, "twin still locked: {b:?}");
    let s = ledger.selectable_utxos().unwrap();
    assert_eq!(s.len(), 1, "only the mature twin selectable: {s:?}");
    assert_eq!(
        s[0].txid,
        mature.txid(),
        "the selectable coin is the matured one"
    );

    // The chain clock reaches the twin's lock → both spendable.
    headers(&mut ledger, &[(13, T0 + 800)]);
    ledger.apply(&tip(13)).unwrap();
    let b = ledger.balances().unwrap();
    assert_eq!(b.available, AMT + 250_000_000, "both matured: {b:?}");
    assert_eq!(b.locked, 0, "{b:?}");
    let s = ledger.selectable_utxos().unwrap();
    assert_eq!(s.len(), 2, "{s:?}");
}

#[test]
fn a_header_time_ahead_of_the_wall_never_unlocks_early() {
    let wall_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let (_dir, mut ledger) = make_ledger("head-room");
    let tx = future_tx(-1, 600, 0, vec![out_p2pkh(ext_hash(), AMT)]);

    // Confirming block carries the real (unmocked) wall time…
    headers(&mut ledger, &[(10, wall_now)]);
    ledger.apply(&mined(&tx, 10)).unwrap();
    ledger.apply(&tip(10)).unwrap();

    // …and the next header jumps 3600 s AHEAD of the real clock. The cap
    // must take the MINIMUM of both clocks, so `now` stays at the wall —
    // the 600 s lock is nowhere near mature, however far the chain clock
    // pretends to be.
    headers(&mut ledger, &[(11, wall_now + 3600)]);
    ledger.apply(&tip(11)).unwrap();
    assert_locked(&ledger);
}

#[test]
fn noting_many_tips_keeps_only_wallet_heights_and_the_newest() {
    let (_dir, mut ledger) = make_ledger("bound");
    // Two wallet txs mined at heights 100 and 200 — the wallet heights.
    let a = normal_tx(1_000);
    let b = normal_tx(2_000);
    ledger.apply(&mined(&a, 100)).unwrap();
    ledger.apply(&mined(&b, 200)).unwrap();

    // Note 5,000 tips (a long sync / live chain): each note is its own
    // process's `Tip`, pruned on save.
    for h in 1..=5_000u64 {
        headers(&mut ledger, &[(h, T0 + h as i64)]);
    }

    let value: Option<String> = ledger
        .db()
        .conn()
        .query_row(
            "SELECT value FROM settings WHERE key = 'ledger.header_times'",
            rusqlite::params![],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    let set: std::collections::BTreeSet<u64> = value
        .expect("the settings row must exist after notes")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|p| p.split_once(':').expect("h:t pair").0.parse().unwrap())
        .collect();
    assert_eq!(
        set,
        std::collections::BTreeSet::from([100u64, 200, 5000]),
        "5,000 noted tips leave at most (wallet heights + 1) entries"
    );
}
