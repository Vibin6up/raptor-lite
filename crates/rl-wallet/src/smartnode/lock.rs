//! P6-X88: the smartnode collateral lock (spec `SMARTNODE-CORE-SPEC.md`
//! §0a and F5, Tier 1 row T1-1: the amount rule only; node tracking is
//! v1.1).
//!
//! The owner, 11-27: "call it a lock … If locked, the wallet will NOT move them
//! under any circumstances until you … unlock them". Core does this with
//! `AutoLockSmartnodeCollaterals` (`wallet.cpp:5009-5023` @458a069) and
//! `lockunspent`. Raptor Lite has no node records yet, so the rule here is
//! the amount alone: a coin of EXACTLY the payable collateral — or the
//! chain's final (forever) amount, whatever the tip (P6-X88b C2) — that is
//! confirmed, not a coinbase and not an asset
//! ([`is_collateral_coin`]) is locked by default. The user unlocks (and
//! locks again) one coin at a time; the coins unlocked are the only state,
//! kept in the wallet's `settings` table under [`UNLOCKED_KEY`]. There is
//! no global off.
//!
//! Fail closed: when that setting cannot be read or parsed,
//! [`read_unlocked`] answers `None` and every collateral coin is locked
//! ([`is_locked`]).

use std::collections::HashSet;

use rl_primitives::amount::COIN;
use rl_primitives::network::{Chain, Params};
use rl_primitives::tx::{OutPoint, Txid};
use rl_store::{StoreError, WalletDb};

use crate::ledger::{FLAG_ASSET, TxStatus, UtxoView};

/// The wallet `settings` key that lists the collateral coins the user
/// unlocked (`<txid display hex>:<vout>`, comma-separated, sorted).
pub const UNLOCKED_KEY: &str = "smartnode.collateral_unlocked";

/// Core's "forever" end height (`INT_MAX` in `SmartnodeCollaterals`).
const FOREVER: u64 = u64::MAX;

/// Mainnet `consensus.nCollaterals` (Core 458a069 `chainparams.cpp:268-275`):
/// `(last height, amount in satoshi)`, read the way
/// `SmartnodeCollaterals::getCollateral` reads it
/// (`smartnode-collaterals.cpp:22-29`): the first entry whose end height is
/// at or above the height, or the `INT_MAX` entry.
const MAINNET_COLLATERALS: [(u64, u64); 6] = [
    (88_720, 600_000 * COIN),
    (132_720, 800_000 * COIN),
    (176_720, 1_000_000 * COIN),
    (220_720, 1_250_000 * COIN),
    (264_720, 1_500_000 * COIN),
    (FOREVER, 1_800_000 * COIN),
];

/// Regtest: Raptor Lite's stand-in, 1,800 RTM (the mainnet figure without
/// three zeros). Core's own regtest collateral is 10 RTM
/// (`chainparams.cpp:721-722`), but 10 RTM is also the funding amount of
/// most live regtest tests (rl-core `tests/send.rs`, rl-cli `e2e_*` and
/// `follow_regtest`, rl-gui `ui_send_live` / `ui_onboarding_live`): with
/// Core's figure every one of those coins would be locked. No Raptor Lite
/// wallet registers a regtest smartnode, so the regtest amount only has to
/// be one no other test uses.
const REGTEST_COLLATERALS: [(u64, u64); 1] = [(FOREVER, 1_800 * COIN)];

/// The payable smartnode collateral at `tip_height`, in satoshi
/// (1,800,000 RTM on mainnet today). An unknown tip reads the last
/// (`INT_MAX`) entry, which is where every chain is now.
#[must_use]
pub fn payable_collateral_sat(params: &Params, tip_height: Option<u64>) -> u64 {
    let schedule: &[(u64, u64)] = match params.chain {
        Chain::Mainnet => &MAINNET_COLLATERALS,
        Chain::Regtest => &REGTEST_COLLATERALS,
    };
    let height = tip_height.unwrap_or(FOREVER);
    schedule
        .iter()
        .find(|(last, _)| *last == FOREVER || height <= *last)
        .map_or(0, |(_, amount)| *amount)
}

/// The chain's final (`INT_MAX`) collateral amount, in satoshi (mainnet
/// 1,800,000 RTM; regtest 1,800 RTM). P6-X88b C2: a coin of the FINAL amount
/// is a collateral whatever the ledger tip — a confirmed 1,800,000 RTM coin
/// is a live smartnode's collateral even when the tip still sits below
/// 264,720, where [`payable_collateral_sat`] reads an earlier step.
#[must_use]
pub fn final_collateral_sat(params: &Params) -> u64 {
    let schedule: &[(u64, u64)] = match params.chain {
        Chain::Mainnet => &MAINNET_COLLATERALS,
        Chain::Regtest => &REGTEST_COLLATERALS,
    };
    schedule
        .iter()
        .find(|(last, _)| *last == FOREVER)
        .map_or(0, |(_, amount)| *amount)
}

/// The coin looks like a smartnode collateral: unspent, mined (`Confirmed`
/// or `Final`), not a coinbase, not an asset output, and EXACTLY the payable
/// collateral at `tip_height` — or, P6-X88b C2, exactly the chain's final
/// (forever) amount, so a live 1.8M mainnet collateral stays locked whatever
/// the tip. One satoshi more or less is a normal coin.
#[must_use]
pub fn is_collateral_coin(v: &UtxoView, params: &Params, tip_height: Option<u64>) -> bool {
    v.spent_by.is_none()
        && matches!(v.status, TxStatus::Confirmed | TxStatus::Final)
        && v.height.is_some()
        && !v.is_coinbase
        && v.flags & FLAG_ASSET == 0
        && v.asset_id.is_none()
        && (v.amount_sat == payable_collateral_sat(params, tip_height)
            || v.amount_sat == final_collateral_sat(params))
}

/// The coins the user unlocked.
pub type Unlocked = HashSet<OutPoint>;

/// The outpoint of a ledger row.
#[must_use]
pub fn outpoint_of(v: &UtxoView) -> OutPoint {
    OutPoint {
        txid: v.txid,
        vout: v.vout,
    }
}

/// The coin is a collateral and the user has not unlocked it. `unlocked`
/// is `None` when the lock state could not be read: every collateral is
/// locked then (fail closed).
#[must_use]
pub fn is_locked(
    v: &UtxoView,
    params: &Params,
    tip_height: Option<u64>,
    unlocked: Option<&Unlocked>,
) -> bool {
    is_collateral_coin(v, params, tip_height)
        && !unlocked.is_some_and(|u| u.contains(&outpoint_of(v)))
}

/// `<txid display hex>:<vout>`, the stored form of one outpoint.
#[must_use]
pub fn outpoint_text(op: &OutPoint) -> String {
    format!("{}:{}", op.txid.to_display_hex(), op.vout)
}

/// Parse the stored list. Any malformed entry makes the whole value
/// unreadable (`None`), so the caller locks every collateral.
#[must_use]
pub fn parse_unlocked(text: &str) -> Option<Unlocked> {
    let mut set = Unlocked::new();
    for item in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (txid, vout) = item.split_once(':')?;
        let txid = Txid::from_display_hex(txid).ok()?;
        let vout = vout.parse::<u32>().ok()?;
        set.insert(OutPoint { txid, vout });
    }
    Some(set)
}

/// The stored form of `set`: sorted, comma-separated.
#[must_use]
pub fn format_unlocked(set: &Unlocked) -> String {
    let mut items: Vec<String> = set.iter().map(outpoint_text).collect();
    items.sort();
    items.join(",")
}

/// The wallet's unlocked collateral coins: an empty set when nothing was
/// ever unlocked, `None` when the setting cannot be read or parsed (fail
/// closed: every collateral stays locked).
#[must_use]
pub fn read_unlocked(db: &WalletDb) -> Option<Unlocked> {
    match db.settings_get(UNLOCKED_KEY) {
        Ok(Some(text)) => parse_unlocked(&text),
        Ok(None) => Some(Unlocked::new()),
        Err(_) => None,
    }
}

/// Persist the unlocked coins.
///
/// # Errors
/// The store's write error.
pub fn write_unlocked(db: &WalletDb, set: &Unlocked) -> Result<(), StoreError> {
    db.settings_set(UNLOCKED_KEY, &format_unlocked(set))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use rl_primitives::hash::Hash256;

    const RT: Params = Params::REGTEST;
    const MAIN: Params = Params::MAINNET;

    fn view(amount_sat: u64) -> UtxoView {
        UtxoView {
            txid: Hash256::of(b"x88-collateral"),
            vout: 1,
            address: "addr".into(),
            amount_sat,
            status: TxStatus::Confirmed,
            height: Some(500),
            is_coinbase: false,
            spent_by: None,
            flags: 0,
            asset_id: None,
            asset_amount: None,
            asset_unique_id: None,
        }
    }

    #[test]
    fn the_payable_amount_follows_cores_schedule() {
        assert_eq!(payable_collateral_sat(&MAIN, None), 1_800_000 * COIN);
        assert_eq!(
            payable_collateral_sat(&MAIN, Some(2_000_000)),
            1_800_000 * COIN
        );
        assert_eq!(
            payable_collateral_sat(&MAIN, Some(264_721)),
            1_800_000 * COIN
        );
        assert_eq!(
            payable_collateral_sat(&MAIN, Some(264_720)),
            1_500_000 * COIN
        );
        assert_eq!(payable_collateral_sat(&MAIN, Some(100_000)), 800_000 * COIN);
        assert_eq!(payable_collateral_sat(&MAIN, Some(1)), 600_000 * COIN);
        // Every step's last height and the first height after it (Core's
        // `height <= last` rule).
        let steps = [
            (88_720, 600_000, 800_000),
            (132_720, 800_000, 1_000_000),
            (176_720, 1_000_000, 1_250_000),
            (220_720, 1_250_000, 1_500_000),
            (264_720, 1_500_000, 1_800_000),
        ];
        for (last, at, after) in steps {
            assert_eq!(
                payable_collateral_sat(&MAIN, Some(last)),
                at * COIN,
                "at {last}"
            );
            assert_eq!(
                payable_collateral_sat(&MAIN, Some(last + 1)),
                after * COIN,
                "after {last}"
            );
        }
        assert_eq!(payable_collateral_sat(&RT, None), 1_800 * COIN);
        assert_eq!(payable_collateral_sat(&RT, Some(300)), 1_800 * COIN);
    }

    #[test]
    fn exactly_the_collateral_is_locked() {
        assert!(is_collateral_coin(&view(1_800 * COIN), &RT, Some(600)));
        assert!(is_locked(
            &view(1_800 * COIN),
            &RT,
            Some(600),
            Some(&Unlocked::new())
        ));
        let mut main = view(1_800_000 * COIN);
        main.status = TxStatus::Final;
        assert!(is_collateral_coin(&main, &MAIN, Some(2_000_000)));
        // An old (no longer payable) collateral amount is a normal coin.
        assert!(!is_collateral_coin(
            &view(1_500_000 * COIN),
            &MAIN,
            Some(2_000_000)
        ));
    }

    #[test]
    fn the_final_collateral_is_locked_whatever_the_tip() {
        // P6-X88b C2: the 1,800,000 RTM coin is the chain's final (forever)
        // collateral. A confirmed one must stay locked even when the ledger
        // tip sits below 264,720, where the payable amount is an earlier step.
        assert!(is_locked(
            &view(1_800_000 * COIN),
            &MAIN,
            Some(0),
            Some(&Unlocked::new())
        ));
        assert!(is_locked(
            &view(1_800_000 * COIN),
            &MAIN,
            Some(100_000),
            Some(&Unlocked::new())
        ));
        // The payable amount of each era is still locked as before (the
        // schedule is untouched).
        assert!(is_locked(
            &view(600_000 * COIN),
            &MAIN,
            Some(0),
            Some(&Unlocked::new())
        ));
        assert!(is_locked(
            &view(800_000 * COIN),
            &MAIN,
            Some(100_000),
            Some(&Unlocked::new())
        ));
        // An old intermediate amount is a normal coin at a low tip: it is
        // neither that era's payable amount nor the final one.
        assert!(!is_locked(
            &view(1_500_000 * COIN),
            &MAIN,
            Some(100_000),
            Some(&Unlocked::new())
        ));
    }

    #[test]
    fn one_satoshi_off_is_a_normal_coin() {
        assert!(!is_collateral_coin(&view(1_800 * COIN + 1), &RT, Some(600)));
        assert!(!is_collateral_coin(&view(1_800 * COIN - 1), &RT, Some(600)));
        assert!(!is_collateral_coin(
            &view(1_800_000 * COIN - 1),
            &MAIN,
            None
        ));
        assert!(!is_locked(&view(1_800 * COIN + 1), &RT, Some(600), None));
    }

    #[test]
    fn a_coinbase_is_never_a_collateral() {
        let mut v = view(1_800 * COIN);
        v.is_coinbase = true;
        assert!(!is_collateral_coin(&v, &RT, Some(600)));
        assert!(!is_locked(&v, &RT, Some(600), None));
    }

    #[test]
    fn an_asset_output_is_never_a_collateral() {
        let mut flagged = view(1_800 * COIN);
        flagged.flags = FLAG_ASSET;
        assert!(!is_collateral_coin(&flagged, &RT, Some(600)));
        let mut with_id = view(1_800 * COIN);
        with_id.asset_id = Some("11".repeat(32));
        assert!(!is_collateral_coin(&with_id, &RT, Some(600)));
    }

    #[test]
    fn only_a_mined_unspent_coin_is_a_collateral() {
        for status in [
            TxStatus::Unverified,
            TxStatus::Pending,
            TxStatus::Instant,
            TxStatus::Conflicted,
            TxStatus::Dropped,
        ] {
            let mut v = view(1_800 * COIN);
            v.status = status;
            assert!(!is_collateral_coin(&v, &RT, Some(600)), "{status:?}");
        }
        let mut unmined = view(1_800 * COIN);
        unmined.height = None;
        assert!(!is_collateral_coin(&unmined, &RT, Some(600)));
        let mut spent = view(1_800 * COIN);
        spent.spent_by = Some((Hash256::of(b"spender"), 0));
        assert!(!is_collateral_coin(&spent, &RT, Some(600)));
    }

    #[test]
    fn unlock_is_per_coin_and_an_unreadable_state_locks_everything() {
        let v = view(1_800 * COIN);
        let mut unlocked = Unlocked::new();
        unlocked.insert(OutPoint {
            txid: v.txid,
            vout: 0, // another output of the same tx
        });
        assert!(is_locked(&v, &RT, Some(600), Some(&unlocked)));
        unlocked.insert(outpoint_of(&v));
        assert!(!is_locked(&v, &RT, Some(600), Some(&unlocked)));
        // Fail closed: no readable state.
        assert!(is_locked(&v, &RT, Some(600), None));
    }

    #[test]
    fn the_stored_list_round_trips_and_a_bad_entry_reads_as_unreadable() {
        let a = OutPoint {
            txid: Hash256::of(b"a"),
            vout: 3,
        };
        let b = OutPoint {
            txid: Hash256::of(b"b"),
            vout: 0,
        };
        let set: Unlocked = [a, b].into_iter().collect();
        let text = format_unlocked(&set);
        assert_eq!(parse_unlocked(&text), Some(set));
        assert_eq!(parse_unlocked(""), Some(Unlocked::new()));
        let good = outpoint_text(&a);
        for bad in [
            "zz:1".to_string(),
            format!("{good},nonsense"),
            format!("{}:x", a.txid.to_display_hex()),
            a.txid.to_display_hex(),
        ] {
            assert_eq!(parse_unlocked(&bad), None, "{bad}");
        }
    }

    #[test]
    fn the_state_persists_in_the_wallet_settings() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rl-x88-lock-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wallet.sqlite");
        let db = WalletDb::create(&path).unwrap();
        db.migrate().unwrap();
        assert_eq!(
            read_unlocked(&db),
            Some(Unlocked::new()),
            "nothing unlocked yet"
        );
        let op = OutPoint {
            txid: Hash256::of(b"c"),
            vout: 2,
        };
        let set: Unlocked = [op].into_iter().collect();
        write_unlocked(&db, &set).unwrap();
        drop(db);
        let db = WalletDb::open(&path).unwrap();
        assert_eq!(read_unlocked(&db), Some(set), "survives a reopen");
        db.settings_set(UNLOCKED_KEY, "garbage").unwrap();
        assert_eq!(read_unlocked(&db), None, "unreadable: fail closed");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
