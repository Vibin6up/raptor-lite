//! P6-X88: the smartnode collateral lock in Core (spec
//! `SMARTNODE-CORE-SPEC.md` F5, Tier 1 row T1-1; the rule itself lives in
//! [`rl_wallet::smartnode::lock`]).
//!
//! The lock hooks in at ONE place, the draft choke point
//! [`crate::send::DraftContext::load`], beside the consolidation hold: a
//! locked coin is moved out of the selectable rows there, so Send, Send
//! max, asset sends, futures, sweeps and input consolidation never see it.
//! `prepare_confirm` checks again before signing (a coin locked after its
//! draft was made), with the typed [`CoreError::CollateralLocked`]. The
//! consolidation confirm re-checks too: its `recheck` asks the lock
//! (`first_locked`) on every round-1 coin before anything is signed, so a
//! coin locked after its consolidation plan was made is refused there with
//! the same error. And the reverse direction, `set_locked` refuses to
//! LOCK a coin a consolidation is already sending (its confirm holds the
//! coin reserved while it signs, and the run keeps it until that coin's
//! transaction is sent, refused or dropped): `CoreError::Other` of
//! `IN_CONSOLIDATION` — locking it now would not stop the transaction that
//! spends it. Unlocking is never refused.
//!
//! Why not `FLAG_FROZEN`: the ledger flag is a stored per-row bit with no
//! Core API, and the lock must hold BY DEFAULT for a coin nobody marked.
//! Setting the bit at ingest would put the rule into every ledger write
//! path; keeping the user's unlocks as a wallet setting leaves the ledger
//! untouched and fails closed (an unreadable setting locks every
//! collateral).

use rl_primitives::network::Params;
use rl_primitives::tx::OutPoint;
use rl_store::WalletDb;
use rl_wallet::ledger::UtxoView;
use rl_wallet::smartnode::lock;

use crate::api::{CollateralCoin, CoreError};
use crate::send;
use crate::wallet_runtime::CoreRuntime;

/// [`set_locked`] for a coin that is not (or no longer) a smartnode
/// collateral of this wallet: spent, moved, or not of the exact amount.
pub(crate) const NOT_A_COLLATERAL: &str =
    "That coin is no longer a smartnode collateral in this wallet.";

/// P6-X88c C1: [`set_locked`] refusing to LOCK a coin a consolidation is
/// sending (it is reserved by a confirm that is signing, or by a run that
/// has not ended): locking it now would strand the consolidation — the next
/// transaction spends it and the smartnode ends. Locking it again once that
/// consolidation finishes works.
pub(crate) const IN_CONSOLIDATION: &str =
    "This coin is in a consolidation that is being sent. Lock it once that finishes.";

/// Move the locked collaterals out of `views` (ledger order kept on both
/// sides) and return them. The lock state is read only when a collateral
/// coin is there; an unreadable state locks every collateral (fail
/// closed).
pub(crate) fn split_locked(
    views: &mut Vec<UtxoView>,
    db: &WalletDb,
    params: &Params,
    tip: Option<u64>,
) -> Vec<UtxoView> {
    if !views
        .iter()
        .any(|v| lock::is_collateral_coin(v, params, tip))
    {
        return Vec::new();
    }
    let unlocked = lock::read_unlocked(db);
    let (locked, kept): (Vec<UtxoView>, Vec<UtxoView>) = std::mem::take(views)
        .into_iter()
        .partition(|v| lock::is_locked(v, params, tip, unlocked.as_ref()));
    *views = kept;
    locked
}

/// The first of `inputs` that is a locked collateral in `views` now.
pub(crate) fn first_locked(
    views: &[UtxoView],
    inputs: impl IntoIterator<Item = OutPoint>,
    db: &WalletDb,
    params: &Params,
    tip: Option<u64>,
) -> Option<OutPoint> {
    // P6-X88b C6: don't clone the whole selectable list before we know there
    // is a collateral coin at all (a wallet with thousands of coins confirms
    // often); the early-out mirrors [`split_locked`].
    if !views
        .iter()
        .any(|v| lock::is_collateral_coin(v, params, tip))
    {
        return None;
    }
    let mut rows = views.to_vec();
    let locked = split_locked(&mut rows, db, params, tip);
    inputs
        .into_iter()
        .find(|op| locked.iter().any(|v| lock::outpoint_of(v) == *op))
}

/// Send max's (and a sweep's) one line for the locked collaterals it left
/// in the wallet; `None` when there are none.
pub(crate) fn left_out_line(locked: &[&UtxoView]) -> Option<String> {
    let total: u64 = locked.iter().map(|v| v.amount_sat).sum();
    let rtm = crate::amount::format_grouped(total);
    match locked.len() {
        0 => None,
        1 => Some(format!(
            "The locked smartnode collateral ({rtm} RTM) is left out and stays in the wallet."
        )),
        n => Some(format!(
            "{n} locked smartnode collaterals ({rtm} RTM) are left out and stay in the wallet."
        )),
    }
}

/// A draft's typed `InsufficientFunds` becomes
/// [`CoreError::CollateralLocked`] (naming the first locked coin) when the
/// locked collaterals would cover the shortfall: "Not enough funds" then
/// says the locked coin is what is missing. Every other error passes
/// through.
pub(crate) fn cover(e: CoreError, locked: &[UtxoView]) -> CoreError {
    match (&e, locked.first()) {
        (
            CoreError::InsufficientFunds {
                required_sats,
                available_sats,
            },
            Some(first),
        ) => {
            let locked_sum: u64 = locked.iter().map(|v| v.amount_sat).sum();
            if available_sats.saturating_add(locked_sum) >= *required_sats {
                CoreError::CollateralLocked {
                    outpoint: lock::outpoint_of(first),
                }
            } else {
                e
            }
        }
        _ => e,
    }
}

/// [`crate::api::Core::collateral_coins`]: every collateral coin of the
/// wallet (unspent, mined, exact amount), sorted by outpoint, each with its
/// lock state.
pub(crate) fn collateral_coins(rt: &CoreRuntime) -> Result<Vec<CollateralCoin>, CoreError> {
    let db = send::wallet_db(rt)?;
    let (mut views, tip) = send::selectable_with_tip(db, rt.params)?;
    let locked = split_locked(&mut views, db, &rt.params, tip);
    let unlocked = views
        .iter()
        .filter(|v| lock::is_collateral_coin(v, &rt.params, tip));
    let mut coins: Vec<CollateralCoin> = locked
        .iter()
        .map(|v| coin_of(v, true))
        .chain(unlocked.map(|v| coin_of(v, false)))
        .collect();
    coins.sort_by(|a, b| {
        (a.outpoint.txid.to_display_hex(), a.outpoint.vout)
            .cmp(&(b.outpoint.txid.to_display_hex(), b.outpoint.vout))
    });
    Ok(coins)
}

fn coin_of(v: &UtxoView, locked: bool) -> CollateralCoin {
    CollateralCoin {
        outpoint: lock::outpoint_of(v),
        address: v.address.clone(),
        amount_sats: v.amount_sat,
        locked,
    }
}

/// [`crate::api::Core::set_collateral_locked`]: lock or unlock ONE
/// collateral coin, persisted in the wallet. Refused for a coin that is
/// not a collateral of this wallet now. Unlocking when the stored state is
/// unreadable starts a fresh list (every other collateral stays locked).
pub(crate) fn set_locked(
    rt: &CoreRuntime,
    outpoint: OutPoint,
    locked: bool,
) -> Result<(), CoreError> {
    let db = send::wallet_db(rt)?;
    let (views, tip) = send::selectable_with_tip(db, rt.params)?;
    let is_collateral = views
        .iter()
        .any(|v| lock::outpoint_of(v) == outpoint && lock::is_collateral_coin(v, &rt.params, tip));
    if !is_collateral {
        return Err(CoreError::Other(NOT_A_COLLATERAL.into()));
    }
    // P6-X88c C1: a lock would not stop a consolidation that already spends
    // this coin, so the user would believe in a lock that does not hold. The
    // coin is reserved by a confirm that is signing, or by a run whose
    // transaction for it is not settled yet; refuse the LOCK. Unlocking is
    // never refused.
    if locked && rt.consolidation.reserved().contains(&outpoint) {
        return Err(CoreError::Other(IN_CONSOLIDATION.into()));
    }
    let stored = lock::read_unlocked(db);
    let readable = stored.is_some();
    let mut unlocked = stored.unwrap_or_default();
    let changed = if locked {
        unlocked.remove(&outpoint)
    } else {
        unlocked.insert(outpoint)
    };
    if changed || !readable {
        lock::write_unlocked(db, &unlocked).map_err(crate::core::map_store)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use rl_primitives::hash::Hash256;
    use rl_wallet::ledger::TxStatus;

    fn row(seed: &[u8], amount_sat: u64) -> UtxoView {
        UtxoView {
            txid: Hash256::of(seed),
            vout: 0,
            address: "a".into(),
            amount_sat,
            status: TxStatus::Confirmed,
            height: Some(10),
            is_coinbase: false,
            spent_by: None,
            flags: 0,
            asset_id: None,
            asset_amount: None,
            asset_unique_id: None,
        }
    }

    const COIN: u64 = crate::amount::COIN;

    #[test]
    fn the_left_out_line_names_one_or_many() {
        assert_eq!(left_out_line(&[]), None);
        let a = row(b"a", 1_800_000 * COIN);
        let b = row(b"b", 1_800_000 * COIN);
        assert_eq!(
            left_out_line(&[&a]).unwrap(),
            "The locked smartnode collateral (1,800,000 RTM) is left out and stays in the wallet."
        );
        assert_eq!(
            left_out_line(&[&a, &b]).unwrap(),
            "2 locked smartnode collaterals (3,600,000 RTM) are left out and stay in the wallet."
        );
    }

    #[test]
    fn insufficient_funds_names_the_locked_coin_only_when_it_would_cover() {
        let c = row(b"c", 1_800 * COIN);
        let short = |required: u64, available: u64| CoreError::InsufficientFunds {
            required_sats: required,
            available_sats: available,
        };
        assert_eq!(
            cover(short(100 * COIN, 5 * COIN), std::slice::from_ref(&c)),
            CoreError::CollateralLocked {
                outpoint: lock::outpoint_of(&c)
            }
        );
        // Even with the collateral the wallet cannot pay: the plain error.
        assert_eq!(
            cover(short(2_000 * COIN, 5 * COIN), std::slice::from_ref(&c)),
            short(2_000 * COIN, 5 * COIN)
        );
        // No locked coin: unchanged.
        assert_eq!(cover(short(100, 5), &[]), short(100, 5));
        // Other errors pass through.
        assert_eq!(
            cover(CoreError::WalletLocked, std::slice::from_ref(&c)),
            CoreError::WalletLocked
        );
    }
}
