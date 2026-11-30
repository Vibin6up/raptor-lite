//! P6-X108: an unfinished first scan reads as Initial, also without its
//! flag.
//!
//! A wallet imported by an older build had its scan marker set back
//! below its own rows while the ledger kept coins at the tip. Only an
//! rc.2 restore/import writes the saved first-scan flag at file
//! creation, so the open found no key and `unsettled_state` said
//! CatchUp: Home showed "catching up" without the "still scanning"
//! note, and sends were not refused.
//!
//! The fix the tests pin: at scan start (once per open, before the
//! first batch moves the marker), a MISSING key is written (`"1"`)
//! when the ledger's highest mined row is more than 2,000 blocks above
//! the stored marker, or the wallet is a restore/import (its `scan_from`
//! is 1) and no scan ever reached the tip (the marker below it).
//! Everything else — the Initial read, the note, the send refusal, the
//! clear at the tip — follows from the key. A key that is present
//! (`"0"`, `"1"` or anything else) is never changed by the check, and a
//! wallet that was simply closed while catching up (no rows more than
//! 2,000 above the marker, not a restore) stays CatchUp.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rl_core::api::{CoreError, Event};
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBlockFetcher, MempoolPhase, ScanBatch, ScanPhase, ScanState,
    SpvError, SpvEvent, SpvRuntime, SpvSide, spv_scan_state,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::Hash256;
use rl_spv::bloom::policy::WatchSet;
use rl_store::WalletDb;
use rl_wallet::ledger::Ledger;

use super::scan_resume::{FakeFetcher, PAYEE, SpyWallet, make_chain, temp_dir};

/// The restored/imported wallet's `scan_from` (a created wallet's is its
/// checkpoint base — larger than 1 — or 0 on regtest).
const RESTORE_SCAN_FROM: &str = "1";
/// A created wallet's `scan_from` in these tests (a checkpoint base).
const CREATED_SCAN_FROM: &str = "100";
/// The `updated_at` stamp set on the flag's settings row between the two
/// opens of the "runs twice" test: any write of the key refreshes it.
const SENTINEL: &str = "2001-01-01T00:00:00Z";

/// A scripted side: headers to `tip`, scan batches of `batch` blocks
/// (0 = one batch to the tip), and a process death when a batch is asked
/// for a start above `dies_at` (the completed batches' persisted resume
/// points stand).
struct Side {
    tip: u64,
    tip_hash: Hash256,
    batch: u64,
    dies_at: Option<u64>,
}

impl SpvSide for Side {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: self.tip,
            hash: self.tip_hash,
            pow_verified_through: self.tip,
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
            chainlocked_height: Some(2),
            live: true,
        })
    }
    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: self.tip,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }
    fn scan_batch(&self, _watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        if let Some(d) = self.dies_at
            && start > d
        {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "the process was killed mid-scan".into(),
            });
        }
        let end = if self.batch == 0 {
            self.tip
        } else {
            (start + self.batch - 1).min(self.tip)
        };
        Ok(ScanBatch {
            scanned: end,
            events: Vec::new(),
            withheld: Vec::new(),
            done: end >= self.tip,
        })
    }
    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }
    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }
    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// One open of the wallet: `setup` writes the wallet db's settings and
/// the ledger's rows (a fresh data dir when `dir` is `None`, the same
/// files on a relaunch), then one `SpvRuntime::startup` runs with the
/// scripted side. Returns the wallet db path and the startup's outcome
/// (a killed scan fails; the tests assert the persisted state).
#[allow(clippy::too_many_arguments)]
fn open(
    dir: Option<&Path>,
    chain_dir: &Path,
    tip: u64,
    tip_hash: Hash256,
    batch: u64,
    dies_at: Option<u64>,
    setup: impl FnOnce(&mut WalletDb, &mut Ledger),
) -> (PathBuf, Result<(), CoreError>) {
    let dir = dir
        .map(PathBuf::from)
        .unwrap_or_else(|| temp_dir("x108-firstscan"));
    let db_path = dir.join("wallet.sqlite");
    let ledger_path = dir.join("ledger.sqlite");
    let fresh = !db_path.exists();
    let mut db = if fresh {
        WalletDb::create(&db_path).unwrap()
    } else {
        WalletDb::open(&db_path).unwrap()
    };
    let mut ledger = if fresh {
        Ledger::create(&ledger_path, Params::REGTEST).unwrap()
    } else {
        Ledger::open(&ledger_path, Params::REGTEST).unwrap()
    };
    setup(&mut db, &mut ledger);
    if fresh {
        // The wallet's address row (like every scripted launch here).
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                rusqlite::params![Address::p2pkh(PAYEE).display(&Params::REGTEST)],
            )
            .unwrap();
    }
    drop(db);
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let fetcher_dyn: Arc<dyn HiddenBlockFetcher> = Arc::new(FakeFetcher::new(&[]));
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side {
            tip,
            tip_hash,
            batch,
            dies_at,
        }),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_chain_dir(chain_dir.to_path_buf())
    .with_hidden_fetcher(Some(fetcher_dyn));
    let outcome = rt.startup(&SpyWallet {
        payee: PAYEE,
        paid: Arc::new(Mutex::new(Vec::new())),
    });
    drop(rt);
    (db_path, outcome)
}

/// One mined (final) row of the payee's in the ledger at `height` —
/// the wallet's coin at that block (a distinct txid per height).
fn mined_row(ledger: &mut Ledger, height: u64) {
    let mut txid = [0u8; 32];
    txid[..8].copy_from_slice(&height.to_le_bytes());
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO utxos (txid, vout, address, amount_sat, height, status) \
             VALUES (?1, 0, ?2, 100_000, ?3, 'Final')",
            rusqlite::params![
                &txid[..],
                Address::p2pkh(PAYEE).display(&Params::REGTEST),
                height as i64
            ],
        )
        .unwrap();
}

fn setting(db_path: &Path, key: &str) -> Option<String> {
    WalletDb::open(db_path).unwrap().settings_get(key).unwrap()
}

fn flag_updated_at(db_path: &Path) -> Option<String> {
    use rusqlite::OptionalExtension;
    let db = WalletDb::open(db_path).unwrap();
    db.conn()
        .query_row(
            "SELECT updated_at FROM settings WHERE key = 'first_scan_pending'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
}

fn stamp_flag_sentinel(db_path: &Path) {
    let db = WalletDb::open(db_path).unwrap();
    db.conn()
        .execute(
            "UPDATE settings SET updated_at = ?1 WHERE key = 'first_scan_pending'",
            rusqlite::params![SENTINEL],
        )
        .unwrap();
}

/// A wallet whose marker sits far below its rows (an import's marker set
/// back, no flag — the older build never wrote one) reads Initial and
/// refuses sends while the first scan runs; the scan to the tip clears
/// the flag, says Settled, and the send gate reads it as allowed.
#[test]
fn a_marker_far_below_the_rows_reads_initial_then_settles_at_the_tip() {
    const TIP: u64 = 5_000;
    const MARKER: u64 = 2_000;
    let (chain_dir, hashes, _blocks) = make_chain("x108-lifecycle", TIP, &HashMap::new());
    let tip_hash = hashes[(TIP - 1) as usize];
    // Open 1: the coin at the tip is 3,000 blocks above the marker —
    // well past the 2,000 gap. Killed after the first batch, mid
    // first scan.
    let (db_path, outcome) = open(
        None,
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(2_500),
        |db, ledger| {
            db.settings_set("scanned_height", &MARKER.to_string())
                .unwrap();
            db.settings_set("scan_from", RESTORE_SCAN_FROM).unwrap();
            mined_row(ledger, TIP);
        },
    );
    assert!(outcome.is_err(), "the killed scan must fail");
    assert_eq!(
        setting(&db_path, "first_scan_pending").as_deref(),
        Some("1"),
        "the missing flag is written: the send gate reads it as refused"
    );
    assert_eq!(
        spv_scan_state(),
        Some(ScanState::Initial),
        "the open reads Initial while the first scan runs"
    );
    // Open 2: the same dir; the scan runs to the tip and settles.
    let (db_path2, outcome) = open(
        Some(db_path.parent().unwrap()),
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        None,
        |_, _| {},
    );
    assert!(outcome.is_ok(), "the relaunch reaches steady: {outcome:?}");
    assert_eq!(
        setting(&db_path2, "first_scan_pending").as_deref(),
        Some("0"),
        "the settled scan clears the flag: the send gate reads it as allowed"
    );
    assert_eq!(spv_scan_state(), Some(ScanState::Settled));
}

/// A restore (scan_from 1) whose scan stopped with nothing above the
/// marker — no rows for condition (a) to see — gets the flag from
/// condition (b): the wallet is a restore and no scan ever reached the
/// tip.
#[test]
fn a_restore_with_no_rows_above_and_no_key_reads_initial() {
    const TIP: u64 = 5_000;
    const MARKER: u64 = 2_000;
    let (chain_dir, hashes, _blocks) = make_chain("x108-restore-norows", TIP, &HashMap::new());
    let tip_hash = hashes[(TIP - 1) as usize];
    let (db_path, outcome) = open(
        None,
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(2_500),
        |db, _| {
            db.settings_set("scanned_height", &MARKER.to_string())
                .unwrap();
            db.settings_set("scan_from", RESTORE_SCAN_FROM).unwrap();
        },
    );
    assert!(outcome.is_err());
    assert_eq!(
        setting(&db_path, "first_scan_pending").as_deref(),
        Some("1"),
        "a restore whose scan never reached the tip is flagged even without rows above"
    );
    assert_eq!(spv_scan_state(), Some(ScanState::Initial));
}

/// A normal wallet closed a year ago (marker old, nothing above it, not
/// a restore) is catching up, not mid first scan: no flag, CatchUp.
#[test]
fn no_rows_above_an_old_marker_stays_catchup() {
    const TIP: u64 = 10_000;
    const MARKER: u64 = 8_000;
    let (chain_dir, hashes, _blocks) = make_chain("x108-old-marker", TIP, &HashMap::new());
    let tip_hash = hashes[(TIP - 1) as usize];
    let (db_path, outcome) = open(
        None,
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(8_500),
        |db, ledger| {
            db.settings_set("scanned_height", &MARKER.to_string())
                .unwrap();
            db.settings_set("scan_from", CREATED_SCAN_FROM).unwrap();
            mined_row(ledger, MARKER); // a row AT the marker: 0 above
        },
    );
    assert!(outcome.is_err());
    assert_eq!(
        setting(&db_path, "first_scan_pending"),
        None,
        "no flag is written for a plain catch-up wallet"
    );
    assert_eq!(spv_scan_state(), Some(ScanState::CatchUp));
}

/// Rows at most 2,000 blocks above the marker (a withheld payment
/// holding a few blocks down) do not flag the wallet: 1,999 above is
/// within the gap, and exactly 2,000 is not MORE than 2,000.
#[test]
fn rows_within_the_gap_above_the_marker_stay_catchup() {
    const TIP: u64 = 5_000;
    const MARKER: u64 = 2_000;
    for (tag, row) in [
        ("x108-gap-1999", MARKER + 1_999),
        ("x108-gap-2000", MARKER + 2_000),
    ] {
        let (chain_dir, hashes, _blocks) = make_chain(tag, TIP, &HashMap::new());
        let tip_hash = hashes[(TIP - 1) as usize];
        let (db_path, outcome) = open(
            None,
            &chain_dir,
            TIP,
            tip_hash,
            1_000,
            Some(2_500),
            |db, ledger| {
                db.settings_set("scanned_height", &MARKER.to_string())
                    .unwrap();
                db.settings_set("scan_from", CREATED_SCAN_FROM).unwrap();
                mined_row(ledger, row);
            },
        );
        assert!(outcome.is_err(), "{tag}");
        assert_eq!(
            setting(&db_path, "first_scan_pending"),
            None,
            "a row {row} ({row_above} above the marker) is within the gap: no flag",
            row_above = row - MARKER
        );
        assert_eq!(spv_scan_state(), Some(ScanState::CatchUp), "{tag}");
    }
}

/// A flag that is present is never changed by the check: a settled
/// marker ("0") with rows above the marker stays "0" (the open's row
/// stamp untouched — the check wrote nothing).
#[test]
fn a_settled_flag_with_rows_above_is_untouched() {
    const TIP: u64 = 5_000;
    const MARKER: u64 = 2_000;
    let (chain_dir, hashes, _blocks) = make_chain("x108-settled-flag", TIP, &HashMap::new());
    let tip_hash = hashes[(TIP - 1) as usize];
    let (db_path, outcome) = open(
        None,
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(2_500),
        |db, ledger| {
            db.settings_set("scanned_height", &MARKER.to_string())
                .unwrap();
            db.settings_set("scan_from", RESTORE_SCAN_FROM).unwrap();
            db.settings_set("first_scan_pending", "0").unwrap();
            stamp_flag_sentinel_via(db);
            mined_row(ledger, TIP);
        },
    );
    assert!(outcome.is_err());
    assert_eq!(
        setting(&db_path, "first_scan_pending").as_deref(),
        Some("0"),
        "a present flag is never changed by the check"
    );
    assert_eq!(
        flag_updated_at(&db_path).as_deref(),
        Some(SENTINEL),
        "the open wrote nothing to the row"
    );
    assert_eq!(
        spv_scan_state(),
        Some(ScanState::CatchUp),
        "a settled marker reads CatchUp, not Initial"
    );
}

/// The CLI's restore writes the flag at file creation (the same path as
/// the GUI's) and its scan stops mid-way: the first open reads Initial
/// with the pending flag, and the reopen keeps it (the check never
/// touches a present key) while the scan continues from where it
/// stopped.
#[test]
fn a_cli_restore_stopped_midway_reads_initial_on_reopen() {
    const TIP: u64 = 5_000;
    let (chain_dir, hashes, _blocks) = make_chain("x108-cli-restore", TIP, &HashMap::new());
    let tip_hash = hashes[(TIP - 1) as usize];
    let (db_path, outcome) = open(
        None,
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(2_500),
        |db, _| {
            db.settings_set("first_scan_pending", "1").unwrap();
            db.settings_set("scan_from", RESTORE_SCAN_FROM).unwrap();
        },
    );
    assert!(outcome.is_err(), "the restore's scan is killed mid-way");
    assert_eq!(
        setting(&db_path, "first_scan_pending").as_deref(),
        Some("1"),
        "the restore's own flag stands"
    );
    assert_eq!(
        spv_scan_state(),
        Some(ScanState::Initial),
        "the restore's open reads Initial"
    );
    let (db_path2, outcome) = open(
        Some(db_path.parent().unwrap()),
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(2_500),
        |_, _| {},
    );
    assert!(outcome.is_err(), "the reopen's scan is killed mid-way too");
    assert_eq!(
        setting(&db_path2, "first_scan_pending").as_deref(),
        Some("1"),
        "the reopened restore keeps its pending flag"
    );
    assert_eq!(
        spv_scan_state(),
        Some(ScanState::Initial),
        "the reopen reads Initial while the first scan continues"
    );
}

/// Running the check on two opens writes the key once: the first open
/// (no key) writes it, and the second open (key present) leaves the
/// row exactly where the first left it (the row stamp untouched).
#[test]
fn running_the_check_twice_writes_once() {
    const TIP: u64 = 5_000;
    const MARKER: u64 = 2_000;
    let (chain_dir, hashes, _blocks) = make_chain("x108-two-opens", TIP, &HashMap::new());
    let tip_hash = hashes[(TIP - 1) as usize];
    let (db_path, outcome) = open(
        None,
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(2_500),
        |db, ledger| {
            db.settings_set("scanned_height", &MARKER.to_string())
                .unwrap();
            db.settings_set("scan_from", RESTORE_SCAN_FROM).unwrap();
            mined_row(ledger, TIP);
        },
    );
    assert!(outcome.is_err());
    assert_eq!(
        setting(&db_path, "first_scan_pending").as_deref(),
        Some("1"),
        "the first open writes the missing flag"
    );
    stamp_flag_sentinel(&db_path);
    let (_, outcome) = open(
        Some(db_path.parent().unwrap()),
        &chain_dir,
        TIP,
        tip_hash,
        1_000,
        Some(2_500),
        |_, _| {},
    );
    assert!(outcome.is_err());
    assert_eq!(
        setting(&db_path, "first_scan_pending").as_deref(),
        Some("1"),
        "the second open leaves the key as the first wrote it"
    );
    assert_eq!(
        flag_updated_at(&db_path).as_deref(),
        Some(SENTINEL),
        "the second open wrote nothing to the row"
    );
}

/// [`stamp_flag_sentinel`] through a `&WalletDb` (the open's setup
/// holds one).
fn stamp_flag_sentinel_via(db: &WalletDb) {
    db.conn()
        .execute(
            "UPDATE settings SET updated_at = ?1 WHERE key = 'first_scan_pending'",
            rusqlite::params![SENTINEL],
        )
        .unwrap();
}
