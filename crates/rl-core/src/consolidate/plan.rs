//! `plan_consolidation` (P6-V24a; consolidation spec §2.2): the wallet's
//! coins → V12's round plan → the API's [`ConsolidationPlan`]. No key is
//! used; nothing is signed or sent.

use rl_wallet::coinselect::consolidate::{
    CONSOLIDATE_MAX_ROUND1_TXS, ConsolidationCoin, EmptyReason, InputSource,
    plan_consolidation_including_dust,
};
use std::collections::HashSet;

use rl_primitives::tx::OutPoint;
use rl_wallet::coinselect::consolidate::is_economic;
use rl_wallet::coinselect::{self, Coin, DUST_LIMIT_SATS, FeeRate};
use rl_wallet::ledger::{
    FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, Ledger, TxStatus,
};

use super::{RUNNING, n32, store_plan};
use crate::Address;
use crate::api::{
    ConsolidationEmpty, ConsolidationPlan, ConsolidationRound, CoreError, SyncProgress,
};
use crate::send::{self, DraftContext};
use crate::wallet_runtime::{CHAIN_EXTERNAL, CoreRuntime};

/// A zero threshold.
const ZERO_THRESHOLD: &str = "Enter an amount above zero.";

/// A destination that is not one of this wallet's own addresses.
const NOT_OWN: &str = "Choose one of this wallet's own addresses.";

/// Plan an input consolidation (`Core::plan_consolidation`).
///
/// Order (spec §2.2): a zero threshold and a run in progress are refused
/// first; then `NoWallet`, `WalletLocked` (also a watch-only wallet),
/// `StillSyncing` (P6-X61: [`scan_settled`]), the coins, the fee rate, and
/// the destination.
pub(crate) fn plan(
    rt: &mut CoreRuntime,
    threshold_sats: u64,
    destination: Option<Address>,
    fee_rate_sats_per_vb: Option<u32>,
    include_dust: bool,
) -> Result<ConsolidationPlan, CoreError> {
    if threshold_sats == 0 {
        return Err(CoreError::Other(ZERO_THRESHOLD.into()));
    }
    if rt.consolidation.in_progress() {
        return Err(CoreError::Other(RUNNING.into()));
    }
    let db = send::wallet_db(rt)?;
    send::require_keys(rt)?;
    // P6-X61 (the owner, 11-27): while the scan has not settled the coin list
    // may still change (a coin the scan has not reached yet, a spend it has
    // not seen), so no plan is made: the caller says to wait.
    if !scan_settled(&rt.events.snapshot().sync) {
        return Err(CoreError::StillSyncing);
    }
    // P6-X77-f1 (C3): AND the saved first-scan flag (set at restore /
    // import, cleared at the settled point): the live line above reads
    // settled in a paused first scan and before a sync starts. The same
    // refusal: the page's sentence and its retry fit both.
    if send::first_scan_pending(db)? {
        return Err(CoreError::StillSyncing);
    }
    // The selectable coins, less every reserved one (`load`) and every coin
    // a confirm in flight holds (P6-V33: its own-broadcast hold lands only
    // when the broadcast returns).
    let ctx = DraftContext::load(rt, db)?;
    let rate = send::resolve_rate(db, fee_rate_sats_per_vb)?;
    let held: HashSet<OutPoint> = rt
        .drafts
        .values()
        .filter(|d| d.confirming)
        .flat_map(|d| d.inputs.iter().map(|i| i.outpoint))
        .collect();
    // P6-X44 C3: the unspent `Pending` coins the selectable list leaves out
    // (a run's own new outputs among them), counted as not confirmed yet —
    // P6-X61 C1: those worth moving; the others count as uneconomic.
    let (pending_unlisted, pending_dust) =
        unlisted_pending(rt, db, &ctx, &held, threshold_sats, rate)?;
    let coins: Vec<ConsolidationCoin> = ctx
        .coins()
        .into_iter()
        .filter(|c| !held.contains(&c.outpoint))
        .map(|coin| ConsolidationCoin {
            input_size: coin.input_size,
            coin,
        })
        .collect();
    // P6-X81 (dust): no separate join needed. The selectable list keeps
    // frozen rows (coin selection's `is_spendable` gate is what holds them
    // back), so a joinable dust coin — frozen, dust-sized, Confirmed/Final,
    // no asset/future/immature flag — is already among `coins`; the
    // planner's dust option picks it out. A frozen *pending* coin the list
    // leaves out is counted as uneconomic by `unlisted_pending` below.
    let dest = resolve_destination(rt, destination)?;
    let dest_text = dest.display(&rt.params);
    let dest_input_size = coinselect::input_size(!ctx.is_uncompressed(&dest_text));
    let p = plan_consolidation_including_dust(
        &coins,
        threshold_sats,
        (),
        dest_input_size,
        rate,
        CONSOLIDATE_MAX_ROUND1_TXS,
        include_dust,
    );

    let destination_label = rt
        .own_labels()
        .ok()
        .and_then(|labels| labels.into_iter().find(|(a, _)| *a == dest))
        .map(|(_, l)| l);
    let rounds: Vec<ConsolidationRound> = p
        .rounds
        .iter()
        .map(|r| ConsolidationRound {
            txs: n32(r.txs.len()),
            inputs: n32(r.txs.iter().map(|t| t.inputs.len()).sum()),
            fee_sats: r.fee_sat(),
        })
        .collect();
    // Outputs no later round spends.
    let spent_again: usize = p
        .rounds
        .iter()
        .flat_map(|r| &r.txs)
        .flat_map(|t| &t.inputs)
        .filter(|i| matches!(i.source, InputSource::Output { .. }))
        .count();
    let result_coins = n32(p.tx_count().saturating_sub(spent_again));
    let mut out = ConsolidationPlan {
        id: None,
        threshold_sats,
        destination: dest.clone(),
        destination_label,
        fee_rate_sats_per_vb: sats_per_vb(rate),
        coins: n32(p.coins),
        total_in_sats: p.total_in_sat,
        total_fee_sats: p.total_fee_sat,
        rounds,
        result_coins,
        skipped_uneconomic: n32(p.uneconomic).saturating_add(pending_dust),
        skipped_unconfirmed: n32(p.skipped_unconfirmed).saturating_add(pending_unlisted),
        left_for_next_run: n32(p.left_for_next_run),
        remaining_under_threshold: n32(p.remaining_under_threshold),
        empty: p.empty_reason.map(|e| match e {
            EmptyReason::NoCoins => ConsolidationEmpty::NoCoins,
            EmptyReason::OneCoin => ConsolidationEmpty::OneCoin,
        }),
    };
    // P6-X44: a run is one round. Round 1 is stored for the confirm; the
    // later rounds stay in `out.rounds` as information only.
    if let Some(round1) = p.rounds.into_iter().next() {
        out.id = Some(store_plan(
            rt,
            &dest,
            dest_text,
            rate,
            include_dust,
            round1.txs,
        )?);
    }
    Ok(out)
}

/// P6-X44 C3: the wallet's unspent `Pending` coins under the threshold
/// that the selectable list leaves out. A run pays a receive address, so its
/// new outputs are such coins until their block (the ledger lists only own
/// change while `Pending`); so is a payment received and not yet in a
/// block. The planner never sees them, and without this count the form
/// right after a run read "Nothing to consolidate" with no "not confirmed
/// yet" note. Counted only: nothing here is offered to the planner. A coin
/// a normal send could not spend once confirmed (immature, future-locked,
/// an asset) is not counted, nor one already listed, held by a send being
/// confirmed, or reserved by a consolidation. P6-X81: a frozen *pending*
/// coin is listed or not on its own rule — the dust-sized ones count as
/// uneconomic (a normal send cannot move them at all while frozen), the
/// rest stay out as before (they sit on the Dust list until unfrozen).
///
/// P6-X61 C1: returns `(worth moving, too small to move)` at `rate` (the
/// planner's [`is_economic`] at the coin's real input size): only the first
/// are "not confirmed yet" (a later run takes them); the second count as
/// uneconomic, as the planner counts its own unconfirmed dust.
fn unlisted_pending(
    rt: &CoreRuntime,
    db: &rl_store::WalletDb,
    ctx: &DraftContext,
    held: &HashSet<OutPoint>,
    threshold_sats: u64,
    rate: FeeRate,
) -> Result<(u32, u32), CoreError> {
    let reserved = rt.consolidation.reserved();
    let listed: HashSet<OutPoint> = ctx
        .views
        .iter()
        .map(|v| OutPoint {
            txid: v.txid,
            vout: v.vout,
        })
        .collect();
    let rows =
        Ledger::utxos_on(db.conn()).map_err(|e| CoreError::Other(format!("ledger utxos: {e}")))?;
    let (economic, dust): (Vec<_>, Vec<_>) = rows
        .iter()
        .filter(|v| {
            let op = OutPoint {
                txid: v.txid,
                vout: v.vout,
            };
            let coin = Coin::from(*v);
            // P6-X81: a frozen dust-sized pending coin counts as uneconomic
            // even though `is_spendable` excludes it (a frozen one is never
            // spendable); a frozen coin above the dust limit stays uncounted.
            let frozen_dust = coin.flags & FLAG_FROZEN != 0
                && v.amount_sat <= DUST_LIMIT_SATS
                && coin.flags & (FLAG_ASSET | FLAG_FUTURE_LOCKED | FLAG_IMMATURE) == 0;
            v.spent_by.is_none()
                && v.status == TxStatus::Pending
                && v.amount_sat < threshold_sats
                && (coin.is_spendable() || frozen_dust)
                && !listed.contains(&op)
                && !held.contains(&op)
                && !reserved.contains(&op)
        })
        .partition(|v| is_economic(v.amount_sat, ctx.coin(v).input_size, rate));
    Ok((n32(economic.len()), n32(dust.len())))
}

/// P6-X61 (the owner, 11-27): the wallet's scan has settled, so its coin list
/// is the one a plan may spend. Exactly the onboarding screens' "first scan
/// done" gate (`onboarding_restore::scan_settled` in rl-gui): the latest
/// sync has reached its target and no range below the store base is left
/// uncovered, whatever its phase — an appear scan's last batch reports
/// `Scanning` at the tip and no steady state after it, so the phase alone
/// would refuse a settled wallet until the next block. Before any sync
/// (`Idle` at 0/0: the CLI's one-shot `consolidate` starts none) the
/// stored ledger plans, as before. Whatever makes the onboarding gate
/// stricter in the latest sync's report (P6-X60's hidden second pass) makes
/// this one stricter too; keep the two the same.
pub(crate) fn scan_settled(p: &SyncProgress) -> bool {
    p.uncovered_below.is_none() && p.height >= p.target_height
}

/// The resolved rate in sat/vB (every rate here is a whole number of them).
fn sats_per_vb(rate: FeeRate) -> u32 {
    u32::try_from(rate.sat_per_kb() / 1_000).unwrap_or(u32::MAX)
}

/// Spec §2.2 step 2. `None` = "Your first address": receive index 0, or the
/// current receive address when nothing is allocated yet; a WIF-only
/// wallet's imported address. `Some(a)` must be own: a receive-chain row or
/// an imported key's address (never a change address, never typed by hand
/// from elsewhere).
fn resolve_destination(
    rt: &mut CoreRuntime,
    destination: Option<Address>,
) -> Result<Address, CoreError> {
    let Some(a) = destination else {
        if rt.keychain.is_none() {
            // WIF-only: its imported address.
            return rt.current_receive_address();
        }
        return match first_receive_row(rt)? {
            Some(a) => Ok(a),
            None => rt.current_receive_address(),
        };
    };
    let text = a.display(&rt.params);
    let db = send::wallet_db(rt)?;
    let in_rows = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM addresses WHERE account = 0 AND chain = ?1 AND address = ?2",
            rusqlite::params![CHAIN_EXTERNAL, text],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| CoreError::Io(e.to_string()))?
        > 0;
    let imported = rt.imported.as_ref().is_some_and(|acc| {
        acc.keys()
            .any(|k| k.address(&rt.params).is_ok_and(|s| s == text))
    });
    if !(in_rows || imported) || send::p2pkh_script(&a).is_err() {
        return Err(CoreError::Other(NOT_OWN.into()));
    }
    Ok(a)
}

/// The stored receive address at index 0, if any.
fn first_receive_row(rt: &CoreRuntime) -> Result<Option<Address>, CoreError> {
    let db = send::wallet_db(rt)?;
    let row: Option<String> = match db.conn().query_row(
        "SELECT address FROM addresses WHERE account = 0 AND chain = ?1 AND derivation_index = 0",
        rusqlite::params![CHAIN_EXTERNAL],
        |r| r.get(0),
    ) {
        Ok(s) => Some(s),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(CoreError::Io(e.to_string())),
    };
    row.map(|s| Address::parse(&s, &rt.params).map_err(|e| CoreError::Other(e.to_string())))
        .transpose()
}
