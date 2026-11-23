//! P6-V16b: the plain two-step unlock row (`rl_store::second_factor`).
//! Defaults, hints, the saved wrong-code backoff, the last accepted step,
//! and lenient reads of a missing or damaged row (AGENTS rule 5).

use rl_store::second_factor::{CODE_WAIT_MAX_SECS, code_wait_secs};
use rl_store::testing;
use rl_store::{ResetKind, SecondFactorState, WalletDb};

const NOW: u64 = 1_800_000_000;

fn fresh(tag: &str) -> (std::path::PathBuf, WalletDb) {
    let dir = testing::temp_dir(tag);
    match WalletDb::create(dir.join("wallet.sqlite")) {
        Ok(db) => (dir, db),
        Err(e) => panic!("create the wallet db: {e}"),
    }
}

#[test]
fn a_new_wallet_starts_with_two_step_off_and_no_strikes() {
    let (dir, db) = fresh("sf-default");
    assert_eq!(
        db.second_factor_state().unwrap(),
        SecondFactorState::default()
    );
    let s = SecondFactorState::default();
    assert!(!s.enabled);
    assert_eq!(s.reset_kind, None);
    assert_eq!((s.failed, s.wait_until, s.last_step), (0, 0, None));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hints_are_written_and_read_back() {
    let (dir, db) = fresh("sf-hint");
    db.set_second_factor_hint(true, Some(ResetKind::Code))
        .unwrap();
    let s = db.second_factor_state().unwrap();
    assert!(s.enabled);
    assert_eq!(s.reset_kind, Some(ResetKind::Code));
    db.set_second_factor_hint(true, Some(ResetKind::Words))
        .unwrap();
    assert_eq!(
        db.second_factor_state().unwrap().reset_kind,
        Some(ResetKind::Words)
    );
    db.set_second_factor_hint(false, None).unwrap();
    assert_eq!(
        db.second_factor_state().unwrap(),
        SecondFactorState::default()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Four wrong codes are free; the fifth starts 30 s, doubling to 15
/// minutes. Each strike is on disk when the call returns.
#[test]
fn wrong_codes_count_and_wait_30s_doubling_to_15_minutes() {
    let (dir, db) = fresh("sf-fail");
    let want: [u64; 12] = [0, 0, 0, 0, 30, 60, 120, 240, 480, 900, 900, 900];
    for (i, wait) in want.iter().enumerate() {
        let failed = (i + 1) as u32;
        let s = db.record_code_fail(NOW).unwrap();
        assert_eq!(s.failed, failed);
        assert_eq!(code_wait_secs(failed), *wait, "strike {failed}");
        let until = if *wait == 0 { 0 } else { NOW + wait };
        assert_eq!(s.wait_until, until, "strike {failed}");
        assert_eq!(db.second_factor_state().unwrap(), s, "saved");
    }
    assert_eq!(CODE_WAIT_MAX_SECS, 900);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The counter and the wait survive closing and reopening the file: a
/// restart does not reset them.
#[test]
fn strikes_survive_a_reopen() {
    let dir = testing::temp_dir("sf-reopen");
    let path = dir.join("wallet.sqlite");
    {
        let db = WalletDb::create(&path).unwrap();
        for _ in 0..6 {
            db.record_code_fail(NOW).unwrap();
        }
        db.record_code_ok(None).unwrap();
        for _ in 0..5 {
            db.record_code_fail(NOW).unwrap();
        }
    }
    let db = WalletDb::open(&path).unwrap();
    let s = db.second_factor_state().unwrap();
    assert_eq!((s.failed, s.wait_until), (5, NOW + 30));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_accepted_code_clears_the_strikes_and_keeps_the_newest_step() {
    let (dir, db) = fresh("sf-ok");
    for _ in 0..7 {
        db.record_code_fail(NOW).unwrap();
    }
    db.record_code_ok(Some(60_000_000)).unwrap();
    let s = db.second_factor_state().unwrap();
    assert_eq!((s.failed, s.wait_until), (0, 0));
    assert_eq!(s.last_step, Some(60_000_000));
    // An older step never replaces a newer one; `None` keeps it.
    db.record_code_ok(Some(59_999_999)).unwrap();
    assert_eq!(
        db.second_factor_state().unwrap().last_step,
        Some(60_000_000)
    );
    db.record_code_ok(None).unwrap();
    assert_eq!(
        db.second_factor_state().unwrap().last_step,
        Some(60_000_000)
    );
    db.record_code_ok(Some(60_000_001)).unwrap();
    assert_eq!(
        db.second_factor_state().unwrap().last_step,
        Some(60_000_001)
    );
    // The hints are not touched by code results.
    db.set_second_factor_hint(true, Some(ResetKind::Words))
        .unwrap();
    db.record_code_fail(NOW).unwrap();
    db.record_code_ok(Some(60_000_002)).unwrap();
    let s = db.second_factor_state().unwrap();
    assert!(s.enabled);
    assert_eq!(s.reset_kind, Some(ResetKind::Words));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clearing_resets_everything() {
    let (dir, db) = fresh("sf-clear");
    db.set_second_factor_hint(true, Some(ResetKind::Code))
        .unwrap();
    db.record_code_ok(Some(77)).unwrap();
    for _ in 0..6 {
        db.record_code_fail(NOW).unwrap();
    }
    db.clear_second_factor_state().unwrap();
    assert_eq!(
        db.second_factor_state().unwrap(),
        SecondFactorState::default()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Deleting the row is not an error and not a bypass: it reads as the
/// defaults, and the next write puts it back.
#[test]
fn a_missing_row_reads_as_the_default_and_writes_put_it_back() {
    let (dir, db) = fresh("sf-missing");
    db.set_second_factor_hint(true, Some(ResetKind::Words))
        .unwrap();
    db.conn().execute("DELETE FROM second_factor", []).unwrap();
    assert_eq!(
        db.second_factor_state().unwrap(),
        SecondFactorState::default()
    );
    let s = db.record_code_fail(NOW).unwrap();
    assert_eq!(s.failed, 1);

    db.conn().execute("DELETE FROM second_factor", []).unwrap();
    db.record_code_ok(Some(5)).unwrap();
    assert_eq!(db.second_factor_state().unwrap().last_step, Some(5));

    db.conn().execute("DELETE FROM second_factor", []).unwrap();
    db.set_second_factor_hint(true, None).unwrap();
    assert!(db.second_factor_state().unwrap().enabled);

    db.conn().execute("DELETE FROM second_factor", []).unwrap();
    db.clear_second_factor_state().unwrap();
    assert_eq!(
        db.second_factor_state().unwrap(),
        SecondFactorState::default()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Values this module never writes (negative numbers, text or a blob in a
/// number column) read as the defaults: no panic and no error on disk data.
#[test]
fn damaged_values_read_as_defaults() {
    let (dir, db) = fresh("sf-damaged");
    db.conn()
        .execute(
            "UPDATE second_factor SET failed = -4, wait_until = -1, last_step = -9 WHERE id = 1",
            [],
        )
        .unwrap();
    assert_eq!(
        db.second_factor_state().unwrap(),
        SecondFactorState::default()
    );
    db.conn()
        .execute(
            "UPDATE second_factor SET failed = 'many', wait_until = x'00ff', last_step = 'x' \
             WHERE id = 1",
            [],
        )
        .unwrap();
    assert_eq!(
        db.second_factor_state().unwrap(),
        SecondFactorState::default()
    );
    // A count beyond u32 clamps; the wait stays at the cap.
    db.conn()
        .execute(
            "UPDATE second_factor SET failed = 9000000000 WHERE id = 1",
            [],
        )
        .unwrap();
    assert_eq!(db.second_factor_state().unwrap().failed, u32::MAX);
    let s = db.record_code_fail(NOW).unwrap();
    assert_eq!(s.failed, u32::MAX);
    assert_eq!(s.wait_until, NOW + 900);
    let _ = std::fs::remove_dir_all(&dir);
}
