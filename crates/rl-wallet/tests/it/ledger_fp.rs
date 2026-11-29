//! P6-X64b (X64-DIAG Fix 1): a bloom false positive costs the wallet no
//! ledger work — `would_book` is false for a tx that cannot touch the wallet
//! (no row, pays nothing, spends nothing), so the ScanTx apply path returns
//! before the header-times rewrite and the change-counter bump — and a
//! repeated `note_header_times` with nothing new is a no-op (no string
//! rewrite, no counter bump, no watch-set rebuild).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::OptionalExtension;
use rusqlite::params;

use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::{Chain, Params};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Ledger, LedgerEvent, change_counter};

fn our_hash() -> [u8; 20] {
    [7u8; 20]
}

fn friend_hash() -> [u8; 20] {
    [0xABu8; 20]
}

fn p2pkh_script(h: [u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(&h);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

fn temp_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "rl-wallet-x64b-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is post-epoch")
            .as_nanos()
    ))
}

fn tx(inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs,
        outputs,
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn foreign_input(tag: u8) -> TxIn {
    TxIn {
        prev_out: OutPoint {
            txid: Txid::from_stored([tag; 32]),
            vout: 0,
        },
        script_sig: Vec::new(),
        sequence: 0xFFFFFFFF,
    }
}

/// Watch one P2PKH address in the ledger's addresses table (the wallet's
/// only interest, so everything else is a false positive).
fn watch_addr(ledger: &Ledger) {
    let net = ledger.params();
    let addr = Address::p2pkh(Hash160::from_stored(our_hash())).display(&net);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
            params![&addr],
        )
        .expect("address row inserts");
}

/// The persisted change counter (a fresh connection per read: `ledger` is
/// mutated between reads, so no handle may outlive a call).
fn counter(ledger: &Ledger) -> u64 {
    change_counter(ledger.db().conn()).expect("counter reads")
}

/// The stored `ledger.header_times` row (fresh connection per read).
fn times_row(ledger: &Ledger) -> Option<String> {
    ledger
        .db()
        .conn()
        .query_row(
            "SELECT value FROM settings WHERE key = 'ledger.header_times'",
            params![],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .expect("row reads")
}

/// P6-X64b item 2: re-logging an already-recorded (height, time) pair — a
/// recheck or a redelivered scan tx — must be a NO-OP: no `header_times`
/// rewrite and no change-counter bump, so the cached watch set is not
/// rebuilt for nothing. A different time for the same height (a reorg
/// replacement) and a new height still update.
#[test]
fn note_header_times_repeat_is_a_no_op() {
    let dir = temp_dir("times");
    std::fs::create_dir_all(&dir).unwrap();
    let net = Params::for_chain(Chain::Regtest);
    let mut ledger = Ledger::create(dir.join("w.sqlite"), net).expect("ledger creates");
    let c0 = counter(&ledger);
    assert_eq!(c0, 0, "a fresh ledger has no counter yet");

    // A new height:time writes the row and bumps once.
    ledger.note_header_times(&[(10, 1000)]).expect("first note");
    let c1 = counter(&ledger);
    assert_eq!(c1, c0 + 1, "a recorded height:time bumps once");
    let row1 = times_row(&ledger);

    // The SAME pair again: no rewrite, no bump.
    ledger
        .note_header_times(&[(10, 1000)])
        .expect("repeat note");
    let c2 = counter(&ledger);
    assert_eq!(
        c2, c1,
        "a repeat of the stored (height, time) must not bump"
    );
    assert_eq!(
        times_row(&ledger),
        row1,
        "a repeat must not rewrite the row"
    );

    // A DIFFERENT time for the same height updates and bumps.
    ledger
        .note_header_times(&[(10, 999)])
        .expect("changed time");
    let c3 = counter(&ledger);
    assert_eq!(c3, c1 + 1, "a different time for the same height bumps");

    // A new height appends and bumps.
    ledger.note_header_times(&[(11, 2000)]).expect("new height");
    let c4 = counter(&ledger);
    assert_eq!(c4, c3 + 1, "a new height bumps");

    // The newest entry is what the save keeps (a fresh ledger has no mined
    // heights to retain); re-logging it alone is a no-op again.
    assert_eq!(times_row(&ledger), Some("11:2000".to_string()));
    ledger
        .note_header_times(&[(11, 2000)])
        .expect("repeat newest");
    let c5 = counter(&ledger);
    assert_eq!(c5, c4, "re-logging the stored newest pair must not bump");

    std::fs::remove_dir_all(&dir).ok();
}

/// P6-X64b item 1: `would_book` — will a `Mined` apply of `tx` book anything?
/// A bloom false positive (no row for it, pays nothing the wallet watches,
/// spends nothing the wallet holds) returns false so the caller can skip the
/// whole ledger path; a payment to a watched address, a spend of a held coin,
/// or a tx with an existing row (an unmined own send) all return true, so a
/// real wallet tx in a scanned range can never be missed.
#[test]
fn would_book_is_false_only_for_bloom_false_positives() {
    let dir = temp_dir("would-book");
    std::fs::create_dir_all(&dir).unwrap();
    let net = Params::for_chain(Chain::Regtest);
    let mut ledger = Ledger::create(dir.join("w.sqlite"), net).expect("ledger creates");
    watch_addr(&ledger);

    // (a) A bloom false positive — pays nobody watched, spends nothing held,
    // no row — books nothing.
    let fp = tx(
        vec![foreign_input(1)],
        vec![TxOut {
            value: 1000,
            script: p2pkh_script(friend_hash()),
        }],
    );
    assert!(
        !ledger.would_book(&fp).expect("fp asks"),
        "a false positive books nothing"
    );

    // (b) A payment to the watched address books.
    let paying = tx(
        vec![foreign_input(2)],
        vec![TxOut {
            value: 5000,
            script: p2pkh_script(our_hash()),
        }],
    );
    assert!(
        ledger.would_book(&paying).expect("paying asks"),
        "a payment to a watched address books"
    );

    // (c) A spend of a coin we hold books — book the payment first.
    ledger
        .apply(&LedgerEvent::Mined {
            tx: paying.clone(),
            height: 10,
            block_hash: Hash256::of(&[3u8]),
        })
        .expect("payment books");
    let spend = tx(
        vec![TxIn {
            prev_out: OutPoint {
                txid: paying.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xFFFFFFFF,
        }],
        vec![TxOut {
            value: 4000,
            script: p2pkh_script(friend_hash()),
        }],
    );
    assert!(
        ledger.would_book(&spend).expect("spend asks"),
        "a spend of a held coin books"
    );

    // (d) A tx with an existing row books — an unmined own broadcast that is
    // otherwise a false positive (pays a friend, spends a foreign input)
    // still asks true when it later mines: the row lookup, not relevance,
    // covers it (the `OwnBroadcast` apply created the row).
    let own = tx(
        vec![foreign_input(4)],
        vec![TxOut {
            value: 2000,
            script: p2pkh_script(friend_hash()),
        }],
    );
    ledger
        .apply(&LedgerEvent::OwnBroadcast { tx: own.clone() })
        .expect("own broadcast books a row");
    assert!(
        ledger.would_book(&own).expect("own asks"),
        "a tx with an existing row books"
    );

    std::fs::remove_dir_all(&dir).ok();
}
