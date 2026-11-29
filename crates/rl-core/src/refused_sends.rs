//! P6-X78 (option C, the owner, 11-25; wave4-ASSIGN finding 110 Q1): a retry
//! of a send the network refused can only conflict with it.
//!
//! Raptoreum Core 458a069 has no replace-by-fee: a transaction that spends
//! a coin a mempool transaction already spends is refused
//! ("txn-mempool-conflict", validation.cpp:655-661 — the only exception is
//! a transaction InstantSend waits for). So the wallet offers no Cancel or
//! Speed up on an unconfirmed send — neither could ever reach a node. What
//! it does instead: for 48 h ([`crate::spv::OWN_DROP_SECS`]) after a send
//! two peers refused (`CoreError::BroadcastRejected`: the own-broadcast
//! record undone, its coins offered again), every new send spends at least
//! one coin of EACH such refused send that the ledger still offers. Should
//! a refusing peer have relayed the first send after all, the two conflict
//! and only one of them can ever confirm; the draft says so
//! ([`crate::broadcast::SPENDS_A_REFUSED_COIN`]).
//!
//! The rule lapses for a refused send once none of its coins is offered
//! any more (all spent by recorded transactions, held, or gone): nothing
//! can then double-pay it. Sweeps and input consolidations are moves to
//! the wallet's own addresses and are not bound by it.
//!
//! The record is the wallet database's settings row [`KEY`] — one line per
//! refused send, `<unix seconds> <txid>:<vout>,<txid>:<vout>…` (display-hex
//! txids) — so the rule survives a restart. Every write drops the expired
//! lines and keeps the newest [`MAX_KEPT`]; a failed write keeps the send in
//! memory (`CoreRuntime::refused_unsaved`) for the session. A malformed line
//! is skipped (the row is the wallet's own; a damaged line must not stop
//! every send for good). Timestamps and outpoints only — never a secret.

use rl_primitives::tx::{OutPoint, Txid};
use rl_store::WalletDb;
use rl_wallet::coinselect::{Coin, SelectError, Selection};

use crate::api::{CoreError, DraftId};
use crate::wallet_runtime::CoreRuntime;

/// The settings row the refused sends are kept in.
pub(crate) const KEY: &str = "send.refused_recent";

/// The most refused sends kept (the newest).
const MAX_KEPT: usize = 16;

/// The window: as long as an unconfirmed own send is held (48 h).
const WINDOW_SECS: i64 = crate::spv::OWN_DROP_SECS as i64;

/// The refusal when a send would not spend a coin of every live refused
/// send (a "Send again at Priority" re-draft over one refused send's coins
/// while another refused send is live; the selectors never get here).
pub(crate) const NOT_COVERED: &str = "this send does not spend a coin of every send the network refused in the last 48 hours; draft it again";

/// One refused send: when, and the coins it spent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RefusedSend {
    pub at: i64,
    pub inputs: Vec<OutPoint>,
}

/// Inside the window — either side of `now`, so a clock set back cannot
/// stretch the rule past 48 h after it is set right again.
fn live(at: i64, now: i64) -> bool {
    now.saturating_sub(at).saturating_abs() < WINDOW_SECS
}

fn parse(row: &str) -> Vec<RefusedSend> {
    row.lines()
        .filter_map(|line| {
            let (at, coins) = line.trim().split_once(' ')?;
            let at: i64 = at.parse().ok()?;
            let inputs: Option<Vec<OutPoint>> = coins
                .split(',')
                .map(|c| {
                    let (txid, vout) = c.trim().split_once(':')?;
                    Some(OutPoint {
                        txid: Txid::from_display_hex(txid).ok()?,
                        vout: vout.parse().ok()?,
                    })
                })
                .collect();
            let inputs = inputs?;
            (!inputs.is_empty()).then_some(RefusedSend { at, inputs })
        })
        .collect()
}

fn format(sends: &[RefusedSend]) -> String {
    sends
        .iter()
        .map(|s| {
            let coins: Vec<String> = s
                .inputs
                .iter()
                .map(|o| format!("{}:{}", o.txid, o.vout))
                .collect();
            format!("{} {}", s.at, coins.join(","))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Add `send` to the row: expired lines dropped, the newest
/// [`MAX_KEPT`] kept.
fn save(db: &WalletDb, send: RefusedSend, now: i64) -> Result<(), rl_store::StoreError> {
    let mut all = db
        .settings_get(KEY)?
        .map(|row| parse(&row))
        .unwrap_or_default();
    all.retain(|s| live(s.at, now));
    all.push(send);
    if all.len() > MAX_KEPT {
        all.drain(..all.len() - MAX_KEPT);
    }
    db.settings_set(KEY, &format(&all))
}

/// The broadcast of `draft` returned. Two peers refused it
/// (`BroadcastRejected` — the recorder undid the own-broadcast record, its
/// coins are offered again): remember its coins for 48 h. Any other
/// outcome — accepted, never written to a peer, or a refusal whose record
/// could not be undone (the coins stay held) — records nothing. Called
/// before the in-flight entry is released, while it still holds the
/// inputs.
pub(crate) fn note(
    rt: &mut CoreRuntime,
    draft: DraftId,
    sent: &Result<rl_primitives::tx::Txid, CoreError>,
) {
    if !matches!(sent, Err(CoreError::BroadcastRejected { .. })) {
        return;
    }
    let Some(inputs) = rt
        .drafts
        .get(&draft)
        .filter(|d| d.confirming)
        .map(|d| d.inputs.iter().map(|i| i.outpoint).collect::<Vec<_>>())
    else {
        return;
    };
    if inputs.is_empty() {
        return;
    }
    let now = crate::send::now_unix_secs();
    let send = RefusedSend { at: now, inputs };
    let saved = rt
        .db
        .as_ref()
        .is_some_and(|db| save(db, send.clone(), now).is_ok());
    if !saved {
        rt.refused_unsaved.retain(|s| live(s.at, now));
        rt.refused_unsaved.push(send);
        if rt.refused_unsaved.len() > MAX_KEPT {
            let extra = rt.refused_unsaved.len() - MAX_KEPT;
            rt.refused_unsaved.drain(..extra);
        }
    }
}

/// The live refused sends, each as the coins of `offered` it spent (the
/// spendable ones — `offered` is what a draft may select). A refused send
/// none of whose coins is offered any more is left out: the rule has
/// lapsed for it. Identical groups count once. A database read error fails
/// the draft (closed), never skips the rule.
pub(crate) fn groups(
    rt: &CoreRuntime,
    db: &WalletDb,
    offered: &[Coin],
) -> Result<Vec<Vec<Coin>>, CoreError> {
    let now = crate::send::now_unix_secs();
    let mut sends = db
        .settings_get(KEY)
        .map_err(|e| CoreError::Other(e.to_string()))?
        .map(|row| parse(&row))
        .unwrap_or_default();
    sends.extend(rt.refused_unsaved.iter().cloned());
    let mut out: Vec<Vec<Coin>> = Vec::new();
    for s in sends.iter().filter(|s| live(s.at, now)) {
        let group: Vec<Coin> = offered
            .iter()
            .filter(|c| c.is_spendable() && s.inputs.contains(&c.outpoint))
            .cloned()
            .collect();
        if !group.is_empty() && !out.contains(&group) {
            out.push(group);
        }
    }
    Ok(out)
}

/// Every group has a coin among `spent`.
pub(crate) fn covers(spent: &[OutPoint], groups: &[Vec<Coin>]) -> bool {
    groups
        .iter()
        .all(|g| g.iter().any(|c| spent.contains(&c.outpoint)))
}

/// [`covers`] for selected coins.
pub(crate) fn covers_coins(spent: &[Coin], groups: &[Vec<Coin>]) -> bool {
    let ops: Vec<OutPoint> = spent.iter().map(|c| c.outpoint).collect();
    covers(&ops, groups)
}

/// One coin per group to force into a selection: the group's largest
/// (ties: the lower txid, then vout), skipping a group an earlier pick
/// already covers.
pub(crate) fn forced_for(groups: &[Vec<Coin>]) -> Vec<Coin> {
    let mut out: Vec<Coin> = Vec::new();
    for g in groups {
        if g.iter()
            .any(|c| out.iter().any(|o| o.outpoint == c.outpoint))
        {
            continue;
        }
        let best = g.iter().max_by(|a, b| {
            a.amount_sat
                .cmp(&b.amount_sat)
                .then_with(|| b.outpoint.txid.cmp(&a.outpoint.txid))
                .then_with(|| b.outpoint.vout.cmp(&a.outpoint.vout))
        });
        if let Some(c) = best {
            out.push(c.clone());
        }
    }
    out
}

/// The selection a guarded draft path uses: `select(&[])` — the free pick,
/// unchanged — when no refused send is live or the free pick already
/// spends a coin of each; otherwise `select(forced)` with one coin of each
/// group forced in ([`forced_for`]).
pub(crate) fn pick(
    groups: &[Vec<Coin>],
    select: impl Fn(&[Coin]) -> Result<Selection, SelectError>,
) -> Result<Selection, SelectError> {
    let free = select(&[]);
    if groups.is_empty() {
        return free;
    }
    match free {
        Ok(sel) if covers_coins(&sel.coins, groups) => Ok(sel),
        _ => select(&forced_for(groups)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::hash::Hash256;

    fn op(i: u8, vout: u32) -> OutPoint {
        OutPoint {
            txid: Hash256::from_stored([i; 32]),
            vout,
        }
    }

    #[test]
    fn the_row_round_trips_and_skips_damaged_lines() {
        let sends = vec![
            RefusedSend {
                at: 1_700_000_000,
                inputs: vec![op(1, 0), op(2, 3)],
            },
            RefusedSend {
                at: 1_700_000_100,
                inputs: vec![op(3, 1)],
            },
        ];
        let row = format(&sends);
        assert_eq!(parse(&row), sends);
        let damaged = format!("garbage\n{row}\n12 nothex:1\n13 \n");
        assert_eq!(parse(&damaged), sends);
    }

    #[test]
    fn the_window_is_48_hours_either_side() {
        let now = 1_800_000_000;
        assert!(live(now, now));
        assert!(live(now - WINDOW_SECS + 1, now));
        assert!(!live(now - WINDOW_SECS, now));
        assert!(!live(now + WINDOW_SECS, now));
        assert!(live(now + 60, now));
    }
}
