//! P6-V41c (finding 069 items 3-6): the balance read, the query plans
//! and the soft timing numbers.

use super::tests::{generate, p2pkh_script, temp_ledger};
use super::*;
use rl_primitives::tx::{OutPoint, TxIn};
use std::time::{Duration, Instant};

/// Our reward address for [`reward_ledger`].
const REWARD_ADDR: [u8; 20] = [0x5Au8; 20];

/// A smartnode-reward wallet: `n` coinbase coins paying one of our
/// addresses, mined at heights `1..=n`, tip at `n + 50` (so the newest 50
/// coins are still immature: a coin needs 101 confirmations, P6-X36). The owner's live consolidation test uses an
/// address with 3,000+ such inputs.
pub(super) fn reward_ledger(ledger: &mut Ledger, n: usize) {
    let params = ledger.params();
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) \
             VALUES (0, 0, 0, ?1)",
            params![output_address(&p2pkh_script(REWARD_ADDR), &params).expect("p2pkh")],
        )
        .expect("reward address row");
    // One caller transaction: each apply nests as a savepoint.
    ledger.db().conn().execute_batch("BEGIN").expect("begin");
    for i in 0..n {
        let tx = RawTx {
            version: 3,
            tx_type: TX_TYPE_COINBASE,
            inputs: vec![TxIn {
                prev_out: OutPoint {
                    txid: Txid::ZERO,
                    vout: u32::MAX,
                },
                // The height push makes every coinbase txid unique.
                script_sig: (i as u32 + 1).to_le_bytes().to_vec(),
                sequence: u32::MAX,
            }],
            outputs: vec![TxOut {
                value: 1_000_000 + i as u64,
                script: p2pkh_script(REWARD_ADDR),
            }],
            nlocktime: 0,
            extra_payload: vec![],
        };
        ledger
            .apply(&LedgerEvent::Mined {
                tx,
                height: i as u64 + 1,
                block_hash: Hash256::of(b"reward"),
            })
            .expect("apply reward");
    }
    let tip = n as u64 + 50;
    ledger
        .apply(&LedgerEvent::Tip {
            height: tip,
            pow_verified_through: tip,
            chainlocked_height: None,
        })
        .expect("tip");
    ledger.db().conn().execute_batch("COMMIT").expect("commit");
}

fn count(conn: &Connection, sql: &str) -> usize {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0))
        .expect("count") as usize
}

/// Item 3: `balances()` reads the unspent coins only, and only the tx
/// bodies a rule decodes — a mined future coin's (type-7 payload) and an
/// unconfirmed-state coin's on a change address (the own-change input
/// check) — not every coin and every raw transaction.
#[test]
fn balances_reads_only_unspent_coins_and_the_bodies_it_decodes() {
    let (path, mut ledger) = temp_ledger("v41c-reads");
    generate(&mut ledger, 2_000);
    let conn = ledger.db().conn();
    let coins = count(conn, "SELECT COUNT(*) FROM utxos");
    let unspent = count(
        conn,
        "SELECT COUNT(*) FROM utxos WHERE spent_by_txid IS NULL",
    );
    let txs = count(conn, "SELECT COUNT(*) FROM transactions");
    let bodies = count(
        conn,
        "SELECT COUNT(DISTINCT txid) FROM utxos
         WHERE spent_by_txid IS NULL
           AND ((height IS NOT NULL AND (flags & 2) != 0)
                OR (status IN ('Pending', 'Instant')
                    AND address IN (SELECT address FROM addresses WHERE chain = 1)))",
    );
    assert!(unspent < coins, "the fixture carries spent history");
    assert!(bodies > 0 && bodies < txs, "{bodies} of {txs} bodies");

    ledger.balances().expect("balances");
    let (rows, raws) = BALANCE_READS.with(|c| c.get());
    assert_eq!(
        rows, unspent,
        "coin rows read ({coins} coins, {unspent} unspent)"
    );
    assert_eq!(raws, bodies, "tx bodies read ({txs} txs, {bodies} decoded)");
    drop(ledger);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

fn best_of(runs: usize, f: &dyn Fn()) -> Duration {
    let mut t = Duration::MAX;
    for _ in 0..runs {
        let s = Instant::now();
        f();
        t = t.min(s.elapsed());
    }
    t
}

/// Soft numbers for the P6-V41c report (release, ignored):
/// `cargo test -p rl-wallet --release --lib v41c_balances_timing -- --ignored --nocapture`.
#[test]
#[ignore = "manual timing evidence for the P6-V41c report"]
fn v41c_balances_timing() {
    let (path, mut ledger) = temp_ledger("v41c-timing-rewards");
    reward_ledger(&mut ledger, 3_000);
    let coins: i64 = ledger
        .db()
        .conn()
        .query_row("SELECT COUNT(*) FROM utxos", [], |r| r.get(0))
        .expect("count");
    let t = best_of(5, &|| {
        ledger.balances().expect("balances");
    });
    let m = best_of(5, &|| {
        ledger.balances_full_scan().expect("balances");
    });
    eprintln!("v41c balances: reward ledger, {coins} coins: {t:?} (main read {m:?})");
    drop(ledger);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));

    let (path, mut ledger) = temp_ledger("v41c-timing-mixed");
    generate(&mut ledger, 5_000);
    let (coins, unspent): (i64, i64) = ledger
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*), SUM(spent_by_txid IS NULL) FROM utxos",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("count");
    let t = best_of(5, &|| {
        ledger.balances().expect("balances");
    });
    let m = best_of(5, &|| {
        ledger.balances_full_scan().expect("balances");
    });
    eprintln!(
        "v41c balances: mixed 5,000-tx ledger, {coins} coins ({unspent} unspent): {t:?} (main read {m:?})"
    );
    drop(ledger);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// The plan SQLite picks for `sql`, one `detail` line per step.
pub(super) fn plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .expect("explain");
    let n = stmt.parameter_count();
    let binds: Vec<i64> = vec![0; n];
    stmt.query_map(rusqlite::params_from_iter(binds), |r| r.get::<_, String>(3))
        .expect("plan rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("plan")
}

/// Main's hot statements (the "before" plans in the P6-V41c report).
const MAIN_SQL: &[&str] = &[
    "SELECT txid FROM transactions WHERE status != 'Final'",
    "SELECT txid, height FROM transactions WHERE status = 'Confirmed' AND height IS NOT NULL",
    "SELECT txid, vout, height, flags FROM utxos WHERE is_coinbase = 1 AND height IS NOT NULL",
    "SELECT txid, vout, address, amount_sat, status, height, is_coinbase, flags, spent_by_txid FROM utxos",
    "SELECT txid, time, raw FROM transactions",
    "SELECT txid FROM transactions WHERE txid IN (SELECT txid FROM utxos WHERE (flags & ?) != 0 AND spent_by_txid IS NULL)",
    "SELECT DISTINCT height FROM transactions WHERE height IS NOT NULL",
    "UPDATE utxos SET spent_by_txid = NULL, spent_by_vin = NULL WHERE spent_by_txid = ?1",
];

/// Prints the plans (ignored):
/// `cargo test -p rl-wallet --lib v41c_print_query_plans -- --ignored --nocapture`.
#[test]
#[ignore = "prints the query plans for the P6-V41c report"]
fn v41c_print_query_plans() {
    let (path, mut ledger) = temp_ledger("v41c-plans");
    generate(&mut ledger, 400);
    let conn = ledger.db().conn();
    let after = [
        UNFINAL_SQL,
        TIP_CONFIRMED_SQL,
        BALANCE_UNSPENT_SQL,
        BALANCE_META_SQL,
        BALANCE_HELD_SQL,
        COINBASE_YOUNG_SQL,
        COINBASE_FLAGGED_SQL,
    ];
    for sql in MAIN_SQL.iter().chain(after.iter()) {
        eprintln!("PLAN {sql}\n  -> {}", plan(conn, sql).join(" | "));
    }
    drop(ledger);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

// ---------------------------------------------------------------------------
// Item 6: the hot reads use their indexes.

/// Each hot read's plan names its partial index (v10, or v5's Confirmed
/// index) and the id-list reads search the primary key — no table scan.
#[test]
fn hot_reads_use_their_indexes() {
    let (path, mut ledger) = temp_ledger("v41c-plan");
    generate(&mut ledger, 200);
    let conn = ledger.db().conn();
    for (sql, index) in [
        (UNFINAL_SQL, "COVERING INDEX idx_transactions_unfinal"),
        (TIP_CONFIRMED_SQL, "idx_transactions_confirmed"),
        (BALANCE_UNSPENT_SQL, "idx_utxos_unspent"),
        (WATCHED_UNSPENT_SQL, "COVERING INDEX idx_utxos_unspent"),
        (WATCHED_SPENT_SQL, "COVERING INDEX idx_utxos_spent_by"),
        (WATCHED_SPENT_SQL, "COVERING INDEX idx_transactions_unfinal"),
        (COINBASE_YOUNG_SQL, "idx_utxos_coinbase_height"),
        (COINBASE_FLAGGED_SQL, "idx_utxos_immature"),
        (BALANCE_META_SQL, "sqlite_autoindex_transactions_1"),
        (BALANCE_HELD_SQL, "sqlite_autoindex_utxos_1"),
    ] {
        let steps = plan(conn, sql).join(" | ");
        assert!(steps.contains(index), "{sql}\n  -> {steps} (want {index})");
        assert!(
            !steps.contains("SCAN transactions") || steps.contains("USING"),
            "{sql}\n  -> {steps}"
        );
        assert!(
            !steps.contains("SCAN utxos") || steps.contains("USING"),
            "{sql}\n  -> {steps}"
        );
    }
    // P6-X150: asked once per payment booked, so it searches its index and
    // never walks it.
    let steps = plan(conn, COINBASE_YOUNG_SQL).join(" | ");
    assert_eq!(steps.matches("SEARCH utxos").count(), 2, "{steps}");
    assert!(!steps.contains("SCAN utxos"), "{steps}");
    drop(ledger);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// P6-X152: the watch list's index read equals the rule over every coin (the
/// unspent ones, and the spent ones whose spender is not `Final`), in the
/// same order, and the future-locked read equals the filter over all coins.
#[test]
fn watched_outpoints_match_the_rule_over_every_coin() {
    let (path, mut ledger) = temp_ledger("x152-watch");
    generate(&mut ledger, 600);
    let conn = ledger.db().conn();
    // Some spends of every kind: a Final spender, an unfinal one, and one
    // the ledger has no row for.
    let mut spenders: Vec<Vec<u8>> = conn
        .prepare("SELECT txid FROM transactions ORDER BY txid LIMIT 3")
        .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect())
        .expect("spenders");
    conn.execute(
        "UPDATE transactions SET status = 'Final' WHERE txid = ?1",
        [&spenders[0]],
    )
    .expect("final");
    conn.execute(
        "UPDATE transactions SET status = 'Confirmed' WHERE txid = ?1",
        [&spenders[1]],
    )
    .expect("unfinal");
    spenders[2] = vec![0xEEu8; 32];
    for (k, s) in spenders.iter().enumerate() {
        conn.execute(
            "UPDATE utxos SET spent_by_txid = ?1, spent_by_vin = 0 WHERE rowid % 7 = ?2",
            params![s, k as i64],
        )
        .expect("spend");
    }
    conn.execute("UPDATE utxos SET flags = flags | 2 WHERE rowid % 5 = 0", [])
        .expect("lock");
    let unfinal = ledger.unfinal_txids().expect("unfinal");
    let all = ledger.utxos().expect("utxos");
    let want: Vec<OutPoint> = all
        .iter()
        .filter(|u| u.spent_by.is_none_or(|(s, _)| unfinal.contains(&s)))
        .map(|u| OutPoint {
            txid: u.txid,
            vout: u.vout,
        })
        .collect();
    let got = Ledger::watched_outpoints_on(conn).expect("watched");
    assert_eq!(got, want);
    let kept = |k: usize| {
        all.iter()
            .filter(|u| {
                u.spent_by
                    .is_some_and(|(s, _)| s.as_bytes()[..] == spenders[k][..])
            })
            .filter(|u| {
                got.contains(&OutPoint {
                    txid: u.txid,
                    vout: u.vout,
                })
            })
            .count()
    };
    assert_eq!(
        (kept(0), kept(2)),
        (0, 0),
        "a Final spender, an unknown one"
    );
    assert!(kept(1) > 0, "an unfinal spender keeps its coins watched");
    let locked: Vec<UtxoView> = all
        .into_iter()
        .filter(|u| u.is_future_locked() && u.spent_by.is_none())
        .collect();
    assert!(!locked.is_empty());
    assert_eq!(ledger.future_locked_utxos().expect("locked"), locked);
    drop(ledger);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// P6-X152: the balances need the newest header time alone, unless a coin is
/// future-locked; both reads agree on it.
#[test]
fn the_newest_header_time_is_the_last_pair() {
    let (path, ledger) = temp_ledger("x152-times");
    let conn = ledger.db().conn();
    assert!(load_newest_header_time(conn).expect("none").is_empty());
    for (value, newest) in [
        ("5:50", Some((5, 50))),
        ("5:50,9:90,12:120", Some((12, 120))),
        ("5:50,", Some((5, 50))),
        ("", None),
    ] {
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![HEADER_TIMES_KEY, value],
        )
        .expect("set");
        let all = load_header_times(conn).expect("all");
        let one = load_newest_header_time(conn).expect("newest");
        assert_eq!(
            one.last_key_value().map(|(h, t)| (*h, *t)),
            newest,
            "{value:?}"
        );
        assert_eq!(one.last_key_value(), all.last_key_value(), "{value:?}");
        assert_eq!(effective_now(&one), effective_now(&all), "{value:?}");
    }
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, '5:50,x')",
        params![HEADER_TIMES_KEY],
    )
    .expect("set");
    assert!(matches!(
        load_newest_header_time(conn),
        Err(LedgerError::Corrupt(_))
    ));
    drop(ledger);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

// ---------------------------------------------------------------------------
// Item 3: every write path keeps the balances byte for byte.

const RECV: [u8; 20] = [0x11u8; 20];
const CHANGE: [u8; 20] = [0x22u8; 20];
const STRANGER: [u8; 20] = [0xF7u8; 20];

/// A ledger with one receive (chain 0), one change (chain 1) and the
/// reward address (chain 0).
fn wallet(tag: &str) -> (std::path::PathBuf, Ledger) {
    let (path, ledger) = temp_ledger(tag);
    let params = ledger.params();
    for (i, (h, chain)) in [(RECV, 0), (CHANGE, 1), (REWARD_ADDR, 0)]
        .iter()
        .enumerate()
    {
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, ?1, ?2, ?3)",
                params![
                    chain,
                    i as i64,
                    output_address(&p2pkh_script(*h), &params).expect("p2pkh")
                ],
            )
            .expect("address row");
    }
    (path, ledger)
}

fn out(to: [u8; 20], value: u64) -> TxOut {
    TxOut {
        value,
        script: p2pkh_script(to),
    }
}

/// A funding tx paying `value` to `to`; `n` keeps the txids distinct.
fn fund(n: u32, to: [u8; 20], value: u64) -> RawTx {
    super::tests::plain_tx(vec![super::tests::zero_input(n)], vec![out(to, value)])
}

fn spend(prevs: &[(Txid, u32)], outputs: Vec<TxOut>) -> RawTx {
    super::tests::plain_tx(
        prevs
            .iter()
            .map(|(txid, vout)| TxIn {
                prev_out: OutPoint {
                    txid: *txid,
                    vout: *vout,
                },
                script_sig: vec![],
                sequence: u32::MAX,
            })
            .collect(),
        outputs,
    )
}

fn coinbase(height: u64, value: u64) -> RawTx {
    RawTx {
        version: 3,
        tx_type: TX_TYPE_COINBASE,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::ZERO,
                vout: u32::MAX,
            },
            script_sig: (height as u32).to_le_bytes().to_vec(),
            sequence: u32::MAX,
        }],
        outputs: vec![out(REWARD_ADDR, value)],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

fn mined(ledger: &mut Ledger, tx: &RawTx, height: u64) {
    ledger
        .apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height,
            block_hash: Hash256::of(b"v41c"),
        })
        .expect("Mined");
}

fn tip(ledger: &mut Ledger, height: u64) {
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .expect("Tip");
}

fn ev(ledger: &mut Ledger, event: LedgerEvent) {
    ledger.apply(&event).expect("apply");
}

/// The targeted read equals main's full scan and the per-row oracle.
fn agree(ledger: &Ledger) -> Balances {
    let new = ledger.balances().expect("balances");
    let full = ledger.balances_full_scan().expect("full scan");
    let oracle = ledger.balances_oracle().expect("oracle");
    assert_eq!(new, full, "targeted read vs main's whole-table read");
    assert_eq!(new, oracle, "targeted read vs the per-row oracle");
    new
}

fn b(available: u64, pending: u64, instant: u64, locked: u64) -> Balances {
    bm(available, pending, instant, locked, 0)
}

/// [`b`] with a maturing reward inside `locked` (P6-X36).
fn bm(available: u64, pending: u64, instant: u64, locked: u64, maturing: u64) -> Balances {
    Balances {
        available,
        pending,
        instant,
        locked,
        maturing,
    }
}

/// Insert paths: Unverified, Pending, a mined receive, an immature reward,
/// a block-locked and a time-locked future, an asset receipt.
#[test]
fn write_path_inserts_keep_balances() {
    let (path, mut l) = wallet("v41c-insert");
    assert_eq!(agree(&l), b(0, 0, 0, 0));
    ev(
        &mut l,
        LedgerEvent::SeenUnconfirmed {
            tx: fund(1, RECV, 1_000),
            peers: 1,
        },
    );
    assert_eq!(agree(&l), b(0, 0, 0, 0), "Unverified counts nowhere");
    ev(
        &mut l,
        LedgerEvent::SeenUnconfirmed {
            tx: fund(2, RECV, 2_000),
            peers: 2,
        },
    );
    assert_eq!(agree(&l), b(0, 2_000, 0, 0));
    mined(&mut l, &fund(3, RECV, 5_000), 10);
    assert_eq!(agree(&l), b(5_000, 2_000, 0, 0));
    mined(&mut l, &coinbase(11, 7_000), 11);
    assert_eq!(
        agree(&l),
        bm(5_000, 2_000, 0, 7_000, 7_000),
        "immature reward"
    );
    let fut = super::tests::future_tx(vec![out(RECV, 3_000)], 10, -1);
    mined(&mut l, &fut, 12);
    assert_eq!(
        agree(&l),
        bm(5_000, 2_000, 0, 10_000, 7_000),
        "block-locked future"
    );
    l.note_header_times(&[(13, 1_500_000)])
        .expect("header time");
    let fut_t = super::tests::future_tx(vec![out(RECV, 4_000)], -1, 1_000);
    mined(&mut l, &fut_t, 13);
    assert_eq!(
        agree(&l),
        bm(5_000, 2_000, 0, 14_000, 7_000),
        "time-locked future"
    );
    let asset = super::tests::plain_tx(
        vec![super::tests::zero_input(9)],
        vec![TxOut {
            value: 0,
            script: super::tests::asset_out(RECV, 5),
        }],
    );
    mined(&mut l, &asset, 14);
    assert_eq!(
        agree(&l),
        bm(5_000, 2_000, 0, 14_000, 7_000),
        "an asset is 0 RTM"
    );
    drop(l);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// Status changes: an InstantSend lock, a tip that finalizes, a tip that
/// matures a reward and a block-locked future, a header time that fires a
/// time-locked future.
#[test]
fn write_path_status_changes_keep_balances() {
    let (path, mut l) = wallet("v41c-status");
    let pend = fund(1, RECV, 2_000);
    ev(
        &mut l,
        LedgerEvent::SeenUnconfirmed {
            tx: pend.clone(),
            peers: 2,
        },
    );
    assert_eq!(agree(&l), b(0, 2_000, 0, 0));
    ev(&mut l, LedgerEvent::InstantLocked { txid: pend.txid() });
    assert_eq!(agree(&l), b(2_000, 0, 2_000, 0), "Pending -> Instant");
    let recv = fund(2, RECV, 4_000);
    mined(&mut l, &recv, 20);
    tip(&mut l, 26);
    assert_eq!(
        l.status_of(&recv.txid()).expect("status"),
        Some(TxStatus::Final)
    );
    assert_eq!(agree(&l), b(6_000, 0, 2_000, 0));
    mined(&mut l, &coinbase(30, 7_000), 30);
    let fut = super::tests::future_tx(vec![out(RECV, 3_000)], 50, -1);
    mined(&mut l, &fut, 31);
    tip(&mut l, 60);
    assert_eq!(agree(&l), bm(6_000, 0, 2_000, 10_000, 7_000));
    // P6-X36: tip 129 is the reward's 100th confirmation — the future has
    // matured, the reward still matures; its 101st (tip 130) frees it.
    tip(&mut l, 129);
    assert_eq!(
        agree(&l),
        bm(9_000, 0, 2_000, 7_000, 7_000),
        "future matured, the reward at 100 confirmations not yet"
    );
    tip(&mut l, 130);
    assert_eq!(
        agree(&l),
        b(16_000, 0, 2_000, 0),
        "reward matured at 101 confirmations"
    );
    l.note_header_times(&[(130, 1_500_000)])
        .expect("header time");
    let fut_t = super::tests::future_tx(vec![out(RECV, 4_000)], -1, 1_000);
    mined(&mut l, &fut_t, 130);
    l.note_header_times(&[(131, 1_500_100)])
        .expect("header time");
    assert_eq!(agree(&l), b(16_000, 0, 2_000, 4_000), "100 s of 1,000");
    l.note_header_times(&[(132, 1_501_500)])
        .expect("header time");
    assert_eq!(agree(&l), b(20_000, 0, 2_000, 0), "time trigger fired");
    drop(l);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// Reorg, drop and conflict: a rolled-back receive turns Pending, a dropped
/// own send gives its input back, a conflicted receive counts nowhere.
#[test]
fn write_path_reorg_drop_conflict_keep_balances() {
    let (path, mut l) = wallet("v41c-reorg");
    let coin = fund(1, RECV, 10_000);
    mined(&mut l, &coin, 5);
    let late = fund(2, RECV, 3_000);
    mined(&mut l, &late, 8);
    tip(&mut l, 8);
    assert_eq!(agree(&l), b(13_000, 0, 0, 0));
    ev(&mut l, LedgerEvent::Reorg { fork_height: 6 });
    let after = agree(&l);
    assert_ne!(after, b(13_000, 0, 0, 0), "the reorg moved the late coin");
    let send = spend(
        &[(coin.txid(), 0)],
        vec![out(STRANGER, 4_000), out(CHANGE, 5_900)],
    );
    ev(&mut l, LedgerEvent::OwnBroadcast { tx: send.clone() });
    let sent = agree(&l);
    assert_eq!(
        sent.available,
        after.available - 10_000 + 5_900,
        "own change"
    );
    ev(&mut l, LedgerEvent::Dropped { txid: send.txid() });
    assert_eq!(agree(&l), after, "the dropped send gave its input back");
    let foreign = fund(3, RECV, 2_500);
    ev(
        &mut l,
        LedgerEvent::SeenUnconfirmed {
            tx: foreign.clone(),
            peers: 2,
        },
    );
    assert_eq!(agree(&l).pending, after.pending + 2_500);
    ev(
        &mut l,
        LedgerEvent::Conflict {
            txid: foreign.txid(),
            by: fund(4, STRANGER, 2_500).txid(),
        },
    );
    assert_eq!(agree(&l), after, "a conflicted receive counts nowhere");
    drop(l);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// Spend paths: an own send with chain-1 change (own change is Available
/// while unconfirmed), then the same send mined.
#[test]
fn write_path_spend_keeps_balances() {
    let (path, mut l) = wallet("v41c-spend");
    let coin = fund(1, RECV, 10_000);
    mined(&mut l, &coin, 5);
    tip(&mut l, 5);
    assert_eq!(agree(&l), b(10_000, 0, 0, 0));
    let send = spend(
        &[(coin.txid(), 0)],
        vec![out(STRANGER, 3_000), out(CHANGE, 6_900)],
    );
    ev(&mut l, LedgerEvent::OwnBroadcast { tx: send.clone() });
    assert_eq!(agree(&l), b(6_900, 0, 0, 0), "unconfirmed own change");
    mined(&mut l, &send, 6);
    assert_eq!(agree(&l), b(6_900, 0, 0, 0), "mined spend");
    drop(l);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// Consolidation `Sent`: a 40-input own broadcast to a change address
/// (the consolidation flow's shape), then mined.
#[test]
fn write_path_consolidation_sent_keeps_balances() {
    let (path, mut l) = wallet("v41c-consolidate");
    let coins: Vec<RawTx> = (0..40).map(|i| fund(100 + i, RECV, 1_000)).collect();
    for (i, c) in coins.iter().enumerate() {
        mined(&mut l, c, 10 + i as u64);
    }
    tip(&mut l, 60);
    assert_eq!(agree(&l), b(40_000, 0, 0, 0));
    let prevs: Vec<(Txid, u32)> = coins.iter().map(|c| (c.txid(), 0)).collect();
    let sweep = spend(&prevs, vec![out(CHANGE, 39_500)]);
    ev(&mut l, LedgerEvent::OwnBroadcast { tx: sweep.clone() });
    assert_eq!(agree(&l), b(39_500, 0, 0, 0), "consolidation Sent");
    mined(&mut l, &sweep, 61);
    assert_eq!(agree(&l), b(39_500, 0, 0, 0), "consolidation mined");
    drop(l);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

/// The mixed fixture (futures, locked, unconfirmed, assets, spends) agrees
/// before and after a reorg rolls part of it back, and after the next tip.
#[test]
fn generated_ledger_keeps_balances_through_a_reorg() {
    let (path, mut l) = temp_ledger("v41c-gen-reorg");
    generate(&mut l, 1_200);
    let before = agree(&l);
    ev(&mut l, LedgerEvent::Reorg { fork_height: 250 });
    let rolled = agree(&l);
    assert_ne!(before, rolled, "the reorg changed the balances");
    tip(&mut l, 320);
    agree(&l);
    drop(l);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}

// ---------------------------------------------------------------------------
// Item 6: the narrowed Immature-flag refresh equals the full recompute.

/// After each tip, reorg and new reward, every coin's Immature bit equals
/// the rule recomputed over every row (the old full read).
#[test]
fn coinbase_flag_refresh_matches_a_full_recompute() {
    let (path, mut l) = temp_ledger("v41c-flags");
    reward_ledger(&mut l, 300);
    mined(&mut l, &fund(1, REWARD_ADDR, 5_000), 120);
    let check = |l: &Ledger, when: &str| {
        let tip = l.chain.tip_height;
        let conn = l.db().conn();
        let mut stmt = conn
            .prepare("SELECT height, is_coinbase, flags FROM utxos")
            .expect("rows");
        let rows: Vec<(Option<i64>, i64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        let mut immature = 0;
        for (height, coinbase, flags) in rows {
            // The rule covers the mined coinbase rows only.
            let (1, Some(h)) = (coinbase, height) else {
                continue;
            };
            // The rule written out here, apart from the production helper
            // (P6-X36-R C4): fewer than 101 confirmations = immature.
            let want = tip.is_none_or(|t| t.saturating_sub(h as u64) + 1 < 101);
            assert_eq!(flags & 1 != 0, want, "{when}: height {h} tip {tip:?}");
            immature += usize::from(want);
        }
        immature
    };
    assert_eq!(check(&l, "start (tip 350)"), 50);
    tip(&mut l, 360);
    assert_eq!(check(&l, "tip 360"), 40);
    tip(&mut l, 500);
    assert_eq!(check(&l, "tip 500"), 0);
    ev(&mut l, LedgerEvent::Reorg { fork_height: 250 });
    assert!(check(&l, "reorg to 250") > 0);
    tip(&mut l, 340);
    check(&l, "tip 340");
    mined(&mut l, &coinbase(341, 9_000), 341);
    check(&l, "new reward");
    tip(&mut l, 460);
    assert_eq!(check(&l, "tip 460"), 0);
    drop(l);
    let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
}
