//! Input consolidation: the Core side (P6-V24a; finding 039, MF-22;
//! consolidation spec §2).
//!
//! - [`plan`] (in `plan.rs`) turns the wallet's coins into V12's round plan
//!   (`rl_wallet::coinselect::consolidate`) and keeps it as the ONE pending
//!   plan. No key is used.
//! - **One round per run (P6-X44, the owner, 11-26).** Only round 1 of a plan
//!   is ever stored, signed and sent: the wallet's own confirmed coins,
//!   combined. The plan's later rounds (which would spend round 1's
//!   outputs once they are in a block) are information only: they tell the
//!   user that some outputs stay under the threshold, and that a second
//!   run, after a block, finishes the job. No code here can sign or send a
//!   transaction that spends another transaction of the run.
//! - [`confirm_begin`] + [`confirm_finish`] sign every round-1 transaction
//!   at confirm: one runtime lock hold for the gate, the re-check and the
//!   keymap, then one hold per transaction (legacy sighash is O(n²): a
//!   600-input transaction takes a while to sign, and the GUI must not wait
//!   on the slot for the whole run). Each signed transaction passes V32's
//!   [`check_against_draft`] against what the plan showed before it is kept.
//! - The run state holds the signed [`RawTx`]s only: no code of a run reads
//!   `rt.keychain` or `rt.imported` after confirm, so a lock does not stop
//!   it. The runner thread (in `run.rs`, card V24b) sends them once the run
//!   is installed, one after the other, and the run ends with the last
//!   broadcast: it waits for no block.
//!
//! While a confirm signs, its round-1 coins are reserved; afterwards the
//! inputs of every `Queued` transaction are. A reserved coin is left out of
//! every draft path ([`crate::send::DraftContext::load`]) and is stale for
//! a draft made before ([`crate::send::prepare_confirm`]). Nothing of a plan
//! or a run is on disk.

mod plan;
mod run;

use std::collections::{HashMap, HashSet};

use rl_primitives::tx::{OutPoint, RawTx, TxOut};
use rl_wallet::builder::{self, KeySource, PrevOut};
use rl_wallet::coinselect::consolidate::{
    CONSOLIDATE_MAX_INPUTS, InputSource, PlannedTx, consolidation_tx_size,
};
use rl_wallet::coinselect::{self, Coin, FeeRate};
use rl_wallet::ledger::{
    FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, TxStatus as LedgerStatus,
};

use crate::Address;
use crate::api::{ConsolidationStatus, CoreError, Event, PlanId, RunId};
use crate::send::{self, Reviewed, WantedCoin};
use crate::wallet_runtime::CoreRuntime;

pub(crate) use plan::plan;
// P6-X77-f1: `scan_settled` stays X61's consolidation gate (used inside
// `plan`); the send paths now read the saved first-scan flag instead
// (`send::first_scan_pending`), so the re-export the send guard needed is
// gone.
use run::{RunState, RunTx};

/// A run is in progress (planning or confirming refuses).
pub(crate) const RUNNING: &str = "An input consolidation is already running.";

/// A round-1 coin changed between the plan and the confirm (finding 030).
pub(crate) const COINS_CHANGED: &str =
    "The coins changed since this plan was made. Nothing was sent. Review it again.";

/// The input consolidation slot of the runtime (memory only).
#[derive(Default)]
pub(crate) struct ConsolidationSlot {
    /// The one pending plan (a newer plan replaces it; the draft TTL and a
    /// lock drop it).
    pub(crate) plan: Option<PendingPlan>,
    /// Set while a confirm signs: its run id and its round-1 coins.
    signing: Option<SigningHold>,
    /// The running or the last run.
    run: Option<RunState>,
    /// Last plan / run id handed out (monotonic within the process).
    last_id: u64,
}

/// A stored plan: what [`plan`] showed, frozen.
pub(crate) struct PendingPlan {
    id: PlanId,
    /// Unix seconds the plan was made (the draft TTL applies).
    created_at: i64,
    /// The destination, its display text and its P2PKH script.
    dest_text: String,
    dest_script: Vec<u8>,
    /// The fee rate of every transaction.
    rate: FeeRate,
    /// P6-X81: whether this plan was made with the "include dust" option.
    /// Only such a plan may spend frozen coins; the recheck lets a frozen
    /// planned coin through only when this is set (a coin frozen *after*
    /// the plan still fails the recheck).
    include_dust: bool,
    /// Round 1's planned transactions, each with what the user reviewed
    /// (built here the way V32's `seal` builds a draft's). P6-X44: a run is
    /// one round, so a plan's later rounds are never stored.
    txs: Vec<Frozen>,
}

/// One planned transaction and the reviewed values its signed form must
/// reproduce.
struct Frozen {
    tx: PlannedTx,
    reviewed: Reviewed,
}

/// The reserved coins of a confirm that is signing.
struct SigningHold {
    run: RunId,
    reserved: HashSet<OutPoint>,
    /// A stop arrived while signing: the run starts stopped.
    stop: bool,
}

impl ConsolidationSlot {
    /// The coins no draft may take: every round-1 coin of a confirm that is
    /// signing, and the inputs of every `Queued` transaction of the run.
    pub(crate) fn reserved(&self) -> HashSet<OutPoint> {
        let mut set = HashSet::new();
        if let Some(s) = &self.signing {
            set.extend(s.reserved.iter().copied());
        }
        if let Some(r) = &self.run {
            set.extend(r.reserved());
        }
        set
    }

    /// A confirm is signing, or a run has not ended.
    pub(crate) fn in_progress(&self) -> bool {
        self.signing.is_some() || self.run.as_ref().is_some_and(|r| r.end.is_none())
    }

    /// Drop the pending plan once it is `ttl` seconds old at `now`.
    fn purge_expired(&mut self, now: i64, ttl: i64) {
        if self
            .plan
            .as_ref()
            .is_some_and(|p| now.saturating_sub(p.created_at) >= ttl)
        {
            self.plan = None;
        }
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }
}

/// A count as `u32` (saturating; counts here are far below it).
pub(crate) fn n32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The draft TTL applied to the pending plan.
fn purge_expired_plan(rt: &mut CoreRuntime) {
    rt.consolidation
        .purge_expired(send::now_unix_secs(), send::draft_ttl_secs());
}

// ---------------------------------------------------------------------------
// confirm

/// Everything the per-transaction signing steps need, owned (it crosses
/// several runtime lock holds). The key map holds key PATHS and public
/// key hashes, never key material.
pub(crate) struct Signing {
    run: RunId,
    plan: PendingPlan,
    keys: HashMap<String, KeySource>,
    /// Round-1 coins: address and value as the ledger lists them now.
    coins: HashMap<OutPoint, (String, u64)>,
    signed: Vec<RunTx>,
}

/// Confirm, part A (one runtime lock hold, after the password step): the
/// confirm rule as `confirm_gate` applies it — unlocked, the plan known,
/// the spending window — then no run in progress, a broadcaster wired,
/// take the plan, re-check its coins (finding 030), build the key map once
/// and reserve the round-1 coins.
pub(crate) fn confirm_begin(rt: &mut CoreRuntime, id: PlanId) -> Result<Signing, CoreError> {
    if rt.db.is_none() {
        return Err(CoreError::NoWallet);
    }
    if !rt.is_unlocked() {
        return Err(CoreError::WalletLocked);
    }
    send::purge_expired_drafts(rt);
    purge_expired_plan(rt);
    if rt.consolidation.plan.as_ref().map(|p| p.id) != Some(id) {
        return Err(CoreError::UnknownDraft);
    }
    // P6-V17a: the window is looked at once, here, before signing; a
    // closed window keeps the plan.
    if rt.ask_again() && rt.spend_secs_left().is_none() {
        return Err(CoreError::SpendingWindowClosed);
    }
    if rt.consolidation.in_progress() {
        return Err(CoreError::Other(RUNNING.into()));
    }
    // Fail closed before signing (P3-G-F2), as `confirm_gate` does.
    if send::broadcaster_of(rt).is_none() {
        return Err(CoreError::Other(
            "no broadcaster wired (pass --connect, or call rl_core::set_broadcaster)".into(),
        ));
    }
    let Some(plan) = rt.consolidation.plan.take() else {
        return Err(CoreError::UnknownDraft);
    };
    // From here on a failure drops the plan: nothing was signed.
    let coins = recheck(rt, &plan)?;
    let keys = send::keymap(rt.keychain.as_ref(), rt)?;
    // P6-V24a-R: the destination is proven to be the wallet's before
    // anything is signed. The plan took it from an `addresses` row (text
    // on disk); the key map is derived from the loaded keys, so an address
    // in it is one this wallet can sign for. Every output of the run pays
    // it.
    if !keys.contains_key(&plan.dest_text) {
        return Err(CoreError::Other(format!(
            "{}: the destination is not an address of this wallet's keys; nothing was sent",
            send::DRAFT_MISMATCH
        )));
    }
    let run = RunId(rt.consolidation.next_id());
    rt.consolidation.signing = Some(SigningHold {
        run,
        reserved: coins.keys().copied().collect(),
        stop: false,
    });
    Ok(Signing {
        run,
        plan,
        keys,
        coins,
        signed: Vec::new(),
    })
}

/// Finding 030: every round-1 coin is still selectable, spendable,
/// confirmed, of the planned value, and held by nothing else (an in-flight
/// confirm, a run); and P6-X88b C1: none of them is a locked smartnode
/// collateral now (a hit is the typed [`CoreError::CollateralLocked`]).
/// Returns each coin's address and value.
fn recheck(
    rt: &CoreRuntime,
    plan: &PendingPlan,
) -> Result<HashMap<OutPoint, (String, u64)>, CoreError> {
    let db = send::wallet_db(rt)?;
    // P6-X88b C1: read the ledger WITH its tip and ask the smartnode
    // collateral lock before anything is signed, exactly as `send.rs`'s
    // `prepare_confirm` does: a coin of this plan that was locked AFTER the
    // plan was made is refused here (nothing is signed or broadcast).
    let (selectable, tip) = send::selectable_with_tip(db, rt.params)?;
    let plan_inputs: Vec<OutPoint> = plan
        .txs
        .iter()
        .flat_map(|t| t.tx.inputs.iter())
        .filter_map(|i| match i.source {
            InputSource::Coin(op) => Some(op),
            InputSource::Output { .. } => None,
        })
        .collect();
    if let Some(outpoint) =
        crate::collateral::first_locked(&selectable, plan_inputs, db, &rt.params, tip)
    {
        return Err(CoreError::CollateralLocked { outpoint });
    }
    let mut rows: HashMap<OutPoint, rl_wallet::ledger::UtxoView> = selectable
        .into_iter()
        .map(|v| {
            (
                OutPoint {
                    txid: v.txid,
                    vout: v.vout,
                },
                v,
            )
        })
        .collect();
    // P6-X81 (dust): a frozen coin an include-dust plan holds is not in the
    // selectable list — it was frozen on purpose, and this plan spends it on
    // purpose. Look such a planned coin up in the full ledger and let it
    // through when its only exclusion is the frozen bit (a spent, asset,
    // future-locked or immature row still fails the recheck below). A plan
    // made without the option holds no frozen coins, so the look-up stays
    // off and a coin frozen after that plan fails as "coins changed."
    if plan.include_dust {
        let missing: HashSet<OutPoint> = plan
            .txs
            .iter()
            .flat_map(|t| t.tx.inputs.iter())
            .filter_map(|i| match i.source {
                InputSource::Coin(op) if !rows.contains_key(&op) => Some(op),
                _ => None,
            })
            .collect();
        if !missing.is_empty() {
            let ledger = rl_wallet::ledger::Ledger::open_read_only(db.path(), rt.params)
                .map_err(|e| CoreError::Other(format!("ledger open: {e}")))?;
            let all = ledger
                .utxos()
                .map_err(|e| CoreError::Other(format!("utxos: {e}")))?;
            for v in all {
                let op = OutPoint {
                    txid: v.txid,
                    vout: v.vout,
                };
                if missing.contains(&op)
                    && v.spent_by.is_none()
                    && v.flags & FLAG_FROZEN != 0
                    && v.flags & (FLAG_ASSET | FLAG_FUTURE_LOCKED | FLAG_IMMATURE) == 0
                {
                    rows.insert(op, v);
                }
            }
        }
    }
    let mut held = rt.consolidation.reserved();
    for d in rt.drafts.values().filter(|d| d.confirming) {
        held.extend(d.inputs.iter().map(|i| i.outpoint));
    }
    let changed = || CoreError::Other(COINS_CHANGED.into());
    let mut coins = HashMap::new();
    for tx in &plan.txs {
        for input in &tx.tx.inputs {
            let InputSource::Coin(op) = input.source else {
                return Err(changed());
            };
            let row = rows.get(&op).ok_or_else(changed)?;
            let coin = Coin::from(row);
            // P6-X81: the frozen bit does not block a planned coin of an
            // include-dust plan — it got there through the option, so
            // spending it is deliberate. Any other plan's frozen coin (or a
            // coin frozen after the plan) is a change: refuse.
            let flags_ok = coin.flags & (FLAG_ASSET | FLAG_FUTURE_LOCKED | FLAG_IMMATURE) == 0;
            let ok = (coin.is_spendable()
                || (plan.include_dust && flags_ok && coin.flags & FLAG_FROZEN != 0))
                && matches!(coin.status, LedgerStatus::Confirmed | LedgerStatus::Final)
                && row.amount_sat == input.amount_sat
                && !held.contains(&op);
            if !ok {
                return Err(changed());
            }
            coins.insert(op, (row.address.clone(), row.amount_sat));
        }
    }
    Ok(coins)
}

/// Confirm, parts B and C: sign each round-1 transaction in plan order,
/// one runtime lock hold each, then install the run. A failure clears the
/// signing hold; the plan is already gone and nothing was broadcast.
pub(crate) fn confirm_finish(mut sig: Signing) -> Result<RunId, CoreError> {
    for t in 0..sig.plan.txs.len() {
        crate::core::with_runtime(|rt| {
            let res = sign_one(rt, &mut sig, t);
            if res.is_err() {
                release_hold(rt, sig.run);
            }
            res
        })?;
    }
    crate::core::with_runtime(|rt| install(rt, sig))
}

/// Drop the signing hold of `run` (if it is still this run's).
fn release_hold(rt: &mut CoreRuntime, run: RunId) {
    if rt.consolidation.signing.as_ref().map(|s| s.run) == Some(run) {
        rt.consolidation.signing = None;
    }
}

/// Part B for round-1 transaction `t`: inputs as planned, every one a
/// wallet coin the re-check passed (P6-X44: an input naming another
/// transaction of the plan is refused, so no later round can be signed);
/// one output to the destination, no change; the size and the fee
/// re-derived and equal to the plan's; signed, re-verified, and checked
/// against what the plan showed (V32's `check_against_draft`).
fn sign_one(rt: &CoreRuntime, sig: &mut Signing, t: usize) -> Result<(), CoreError> {
    // The runtime this confirm started on, still signing for it (a Core
    // restart in between leaves a fresh slot).
    if rt.consolidation.signing.as_ref().map(|s| s.run) != Some(sig.run) {
        return Err(CoreError::UnknownDraft);
    }
    // A lock in the middle: the keys are gone.
    if rt.keychain.is_none() && rt.imported.is_none() {
        return Err(CoreError::WalletLocked);
    }
    let frozen = &sig.plan.txs[t];
    let planned = &frozen.tx;
    let mismatch = |what: &str| {
        CoreError::Other(format!(
            "{}: {what}; nothing was sent",
            send::DRAFT_MISMATCH
        ))
    };
    if planned.inputs.len() > CONSOLIDATE_MAX_INPUTS {
        return Err(mismatch("more inputs than one transaction may spend"));
    }
    let key_of = |a: &str| sig.keys.get(a).copied();
    let mut inputs = Vec::with_capacity(planned.inputs.len());
    let mut spent = Vec::with_capacity(planned.inputs.len());
    let mut outpoints = Vec::with_capacity(planned.inputs.len());
    let mut input_bytes = 0usize;
    let mut coins = 0u32;
    for pi in &planned.inputs {
        // P6-X44: a wallet coin, or nothing. (The re-check already
        // refused any other source; this is the signer's own line.)
        let InputSource::Coin(outpoint) = pi.source else {
            return Err(mismatch("an input that is not a wallet coin"));
        };
        let (address, value) = sig.coins.get(&outpoint).ok_or_else(|| mismatch("a coin"))?;
        let value = *value;
        coins = coins.saturating_add(1);
        let (input, _) = send::match_one(
            &rt.params,
            address.as_str(),
            &WantedCoin {
                outpoint,
                value,
                prev_script: None,
            },
            &key_of,
        )?;
        input_bytes = input_bytes.saturating_add(pi.input_size);
        // P6-V33-R: each spent value with the coin it belongs to.
        spent.push((outpoint, value));
        outpoints.push(outpoint);
        inputs.push(input);
    }
    // The size and the fee once more, from the inputs as built.
    let size = consolidation_tx_size(inputs.len(), input_bytes);
    if !coinselect::fits_standard(size) {
        return Err(CoreError::TxTooLarge {
            coins: inputs.len(),
        });
    }
    let total = spent.iter().try_fold(0u64, |a, (_, v)| a.checked_add(*v));
    let fee = coinselect::fee_for_size(sig.plan.rate, size);
    if size != planned.size_bytes
        || fee != planned.fee_sat
        || total != Some(planned.inputs_sat)
        || planned.inputs_sat.checked_sub(fee) != Some(planned.output_sat)
        || planned.output_sat < coinselect::DUST_P2PKH
    {
        return Err(mismatch("the transaction does not match its plan"));
    }
    let outputs = vec![TxOut {
        value: planned.output_sat,
        script: sig.plan.dest_script.clone(),
    }];
    let prevouts: Vec<PrevOut> = inputs
        .iter()
        .map(|i| PrevOut {
            value: i.value,
            script: i.prev_script.clone(),
        })
        .collect();
    let signed = builder::build_with(
        &inputs,
        &outputs,
        rt.keychain.as_ref(),
        rt.imported.as_ref(),
    )
    .map_err(send::map_build)?;
    builder::verify_signed(&signed.tx, &prevouts).map_err(send::map_build)?;
    send::check_against_draft(&signed.tx, &spent, &frozen.reviewed)?;
    let txid = signed.tx.txid();
    sig.signed
        .push(RunTx::new(1, signed.tx, txid, outpoints, coins, fee));
    Ok(())
}

/// Part C: install the run (the round-1 coins pass from the signing hold
/// to the run's `Queued` transactions), emit, start the runner thread,
/// return its id. P6-X44: a run is one round. A run in which one
/// transaction spends another's output is refused here, before anything is
/// sent (the signer builds none; this is the runner's own line).
fn install(rt: &mut CoreRuntime, sig: Signing) -> Result<RunId, CoreError> {
    let Some(hold) = rt.consolidation.signing.take_if(|s| s.run == sig.run) else {
        return Err(CoreError::UnknownDraft);
    };
    let mut run = RunState::new(sig.run, 1, sig.signed);
    if run.has_dependants() {
        return Err(CoreError::Other(format!(
            "{}: a transaction spends another one of the same run; nothing was sent",
            send::DRAFT_MISMATCH
        )));
    }
    if hold.stop {
        run.stop();
    }
    let progress = run.take_change();
    let running = run.end.is_none();
    rt.consolidation.run = Some(run);
    if let Some(p) = progress {
        rt.events.emit(Event::Consolidation(p));
    }
    if running {
        run::spawn(rt, sig.run);
    }
    Ok(sig.run)
}

// ---------------------------------------------------------------------------
// status, stop

/// The running or the last run.
pub(crate) fn status(rt: &CoreRuntime) -> Option<ConsolidationStatus> {
    rt.consolidation.run.as_ref().map(RunState::status)
}

/// Stop: drop every transaction not sent yet (a broadcast in flight
/// finishes); a confirm still signing starts its run stopped. Idempotent.
pub(crate) fn stop(rt: &mut CoreRuntime) {
    if let Some(s) = rt.consolidation.signing.as_mut() {
        s.stop = true;
    }
    if let Some(r) = rt.consolidation.run.as_mut()
        && r.stop()
        && let Some(p) = r.take_change()
    {
        rt.events.emit(Event::Consolidation(p));
    }
}

/// The signed transactions of the run, in sending order (test support).
pub(crate) fn signed_txs(rt: &CoreRuntime) -> Vec<RawTx> {
    rt.consolidation
        .run
        .as_ref()
        .map(|r| r.txs.iter().map(|t| t.raw.clone()).collect())
        .unwrap_or_default()
}

/// What the plan shows for one transaction, as V32's check reads it: one
/// output to the destination, the planned fee and size, no special fee.
fn reviewed_for(dest_script: &[u8], tx: &PlannedTx) -> Reviewed {
    Reviewed {
        outputs: vec![(dest_script.to_vec(), Some(tx.output_sat))],
        miner_fee_sats: tx.fee_sat,
        special_fee_sats: None,
        size_bytes: tx.size_bytes,
        change_outputs: vec![],
        future_triggers: None,
        asset_create: None,
        asset_mint: None,
    }
}

/// Store round 1 of a plan as the one pending plan (replacing an earlier
/// one) and return its id. P6-X44: `round1` is all a confirm will sign and
/// send; the plan's later rounds are not kept.
fn store_plan(
    rt: &mut CoreRuntime,
    dest: &Address,
    dest_text: String,
    rate: FeeRate,
    include_dust: bool,
    round1: Vec<PlannedTx>,
) -> Result<PlanId, CoreError> {
    let dest_script = send::p2pkh_script(dest)?;
    let txs = round1
        .into_iter()
        .map(|tx| Frozen {
            reviewed: reviewed_for(&dest_script, &tx),
            tx,
        })
        .collect();
    let id = PlanId(rt.consolidation.next_id());
    rt.consolidation.plan = Some(PendingPlan {
        id,
        created_at: send::now_unix_secs(),
        dest_text,
        dest_script,
        rate,
        include_dust,
        txs,
    });
    Ok(id)
}

#[cfg(test)]
// P6-G07: the tests hold the crate-wide test guard across awaits on purpose
// (one runtime per process, so they run one at a time).
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use rl_primitives::tx::Txid;

    fn plan_at(created_at: i64) -> PendingPlan {
        PendingPlan {
            id: PlanId(1),
            created_at,
            dest_text: String::new(),
            dest_script: Vec::new(),
            rate: FeeRate::ECONOMY,
            include_dust: false,
            txs: Vec::new(),
        }
    }

    /// Spec §2.2 step 5: the pending plan expires with the draft TTL.
    #[test]
    fn the_pending_plan_expires_with_the_draft_ttl() {
        let ttl = send::DRAFT_TTL_SECS;
        let mut slot = ConsolidationSlot {
            plan: Some(plan_at(1_000)),
            ..ConsolidationSlot::default()
        };
        slot.purge_expired(1_000 + ttl - 1, ttl);
        assert!(slot.plan.is_some(), "a plan younger than the TTL stays");
        slot.purge_expired(1_000 + ttl, ttl);
        assert!(slot.plan.is_none(), "a plan as old as the TTL is gone");
    }

    /// A broadcaster that must never be called (V24a broadcasts nothing).
    struct NoSend;

    impl crate::broadcast::Broadcaster for NoSend {
        fn broadcast<'a>(
            &'a self,
            _tx: &'a RawTx,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>>
        {
            panic!("input consolidation must not broadcast at confirm");
        }
    }

    const PW: &str = "Kp4!zW9#mQ2x";
    const COINS: usize = 601;
    /// Of the 601 coins: two round-1 transactions, then one of round 2.
    const THRESHOLD: u64 = 200 * 100_000_000;

    /// A started regtest Core with wallet "w" unlocked, the `NoSend`
    /// broadcaster wired, and 601 confirmed coins of 0.01 RTM on its first
    /// address. The caller holds the test guard (P6-G07).
    async fn wallet_of_601_coins() -> crate::api::Core {
        use crate::api::{Core, CoreConfig, CreateWallet, SecretString};
        use rl_primitives::hash::Hash256;
        use rl_primitives::tx::TxIn;
        use rl_wallet::ledger::{Ledger, LedgerEvent};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rl-consolidate-unit-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::start(CoreConfig {
            data_dir: dir.clone(),
            network: crate::Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        })
        .unwrap_or_else(|e| panic!("Core::start: {e}"));
        core.create_wallet(CreateWallet {
            name: "w".into(),
            password: SecretString::new(PW.to_string()),
            passphrase: None,
        })
        .await
        .unwrap_or_else(|e| panic!("create_wallet: {e}"));
        core.unlock(SecretString::new(PW.to_string()))
            .await
            .unwrap_or_else(|e| panic!("unlock: {e}"));
        crate::core::set_broadcaster(std::sync::Arc::new(NoSend)).unwrap();

        // 601 confirmed coins of 0.01 RTM on the first address: two
        // round-1 transactions, then one round-2 transaction.
        let addr = core.receive_address(None).await;
        let script = send::p2pkh_script(&addr).unwrap();
        let mut ledger = Ledger::open(
            dir.join("regtest").join("wallets").join("w.sqlite"),
            crate::Params::REGTEST,
        )
        .unwrap();
        let mut left = COINS;
        let mut seq = 0u32;
        while left > 0 {
            let n = left.min(200);
            left -= n;
            seq += 1;
            let tx = RawTx {
                version: 1,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::ZERO,
                        vout: seq,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![
                    TxOut {
                        value: 1_000_000,
                        script: script.clone(),
                    };
                    n
                ],
                nlocktime: 0,
                extra_payload: vec![],
            };
            ledger
                .apply(&LedgerEvent::Mined {
                    tx,
                    height: 100,
                    block_hash: Hash256::of(b"consolidate-unit-block"),
                })
                .unwrap();
        }
        ledger
            .apply(&LedgerEvent::Tip {
                height: 100,
                pow_verified_through: 100,
                chainlocked_height: None,
            })
            .unwrap();
        drop(ledger);
        core
    }

    /// P6-V24a-R: V32's check runs on EVERY signed transaction, against
    /// what the plan showed for it, and a refusal frees everything. The
    /// reviewed fee of one transaction is moved 1 sat off what the path
    /// builds — the first round-1 transaction, then the second: the
    /// confirm is refused as a draft mismatch, no run exists, nothing stays
    /// reserved, and a new plan takes every coin again. Red with the check
    /// skipped for the second transaction (the second pass confirms), and
    /// with the signing hold kept on a failed confirm (the first pass
    /// leaves the slot "in progress"). P6-X44: the stored plan holds round
    /// 1 only (two transactions), though the plan shows two rounds.
    #[tokio::test]
    async fn a_transaction_off_its_plan_is_refused_and_frees_the_coins() {
        let _g = crate::core::test_guard(); // P6-G07: this test reaches the runtime slot
        let core = wallet_of_601_coins().await;
        // `round` is the index of the round-1 transaction that is changed.
        for round in [0usize, 1] {
            let plan = core
                .plan_consolidation(THRESHOLD, None, Some(1))
                .await
                .unwrap_or_else(|e| panic!("round {}: plan: {e}", round + 1));
            assert_eq!(plan.coins, n32(COINS), "round {}", round + 1);
            assert_eq!(
                plan.rounds.iter().map(|r| r.txs).collect::<Vec<_>>(),
                vec![2, 1]
            );
            crate::core::with_runtime(|rt| {
                let p = rt.consolidation.plan.as_mut().expect("the pending plan");
                assert_eq!(p.txs.len(), 2, "round 1 only is stored");
                p.txs[round].reviewed.miner_fee_sats += 1;
                Ok(())
            })
            .unwrap();
            let e = core
                .confirm_consolidation_unlocked(plan.id.expect("a stored plan"))
                .await
                .expect_err("a transaction off its plan must not be kept");
            assert!(
                matches!(e, CoreError::Other(ref m) if m.starts_with(send::DRAFT_MISMATCH) && m.contains("a miner fee of")),
                "round {}: {e:?}",
                round + 1
            );
            assert!(core.consolidation_status().await.is_none(), "no run");
            crate::core::with_runtime(|rt| {
                let slot = &rt.consolidation;
                assert!(slot.plan.is_none(), "round {}: the plan is gone", round + 1);
                assert!(!slot.in_progress(), "round {}: nothing signs", round + 1);
                assert!(
                    slot.reserved().is_empty(),
                    "round {}: no coin held",
                    round + 1
                );
                Ok(())
            })
            .unwrap();
        }
        core.shutdown().await;
    }

    /// P6-X61 (the owner, 11-27): no plan while the wallet's scan has not
    /// settled (the onboarding gate: the latest sync below its target, or a
    /// range below the store base not covered, in any phase), and nothing
    /// is stored. A settled steady state plans; so does a scan at its
    /// target with nothing uncovered (an appear scan's last batch says
    /// `Scanning` and no steady state follows it), and `Idle` at 0/0 (no
    /// sync in this process: the CLI's one-shot `consolidate`). Red without
    /// the guard: every case plans.
    #[tokio::test]
    async fn no_plan_while_the_scan_has_not_settled() {
        use crate::api::{Event, SyncPhase, SyncProgress};
        let _g = crate::core::test_guard(); // P6-G07: this test reaches the runtime slot
        let core = wallet_of_601_coins().await;
        let sync = |phase, height, target_height, uncovered_below| {
            crate::core::with_runtime(|rt| {
                rt.events.emit(Event::Sync(SyncProgress {
                    phase,
                    height,
                    target_height,
                    peers: 1,
                    eta_secs: None,
                    last_error: None,
                    next_retry_secs: None,
                    uncovered_below,
                }));
                Ok(())
            })
            .unwrap();
        };
        for (phase, height, target, uncovered, what) in [
            (SyncPhase::Headers, 40, 100, None, "headers below the tip"),
            (SyncPhase::Scanning, 50, 100, None, "the scan"),
            (
                SyncPhase::Scanning,
                100,
                100,
                Some(10),
                "the scan at its target with an uncovered range",
            ),
            (
                SyncPhase::SteadyState,
                99,
                100,
                None,
                "a steady state below its target",
            ),
            (
                SyncPhase::SteadyState,
                100,
                100,
                Some(10),
                "an uncovered range",
            ),
        ] {
            sync(phase, height, target, uncovered);
            let e = core
                .plan_consolidation(THRESHOLD, None, Some(1))
                .await
                .expect_err(what);
            assert_eq!(e, CoreError::StillSyncing, "{what}");
            crate::core::with_runtime(|rt| {
                assert!(rt.consolidation.plan.is_none(), "{what}: nothing stored");
                Ok(())
            })
            .unwrap();
        }
        sync(SyncPhase::SteadyState, 100, 100, None);
        let plan = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("settled: {e}"));
        assert_eq!(plan.coins, n32(COINS));
        sync(SyncPhase::Scanning, 100, 100, None);
        let plan = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("a scan at its target: {e}"));
        assert_eq!(plan.coins, n32(COINS));
        sync(SyncPhase::Idle, 0, 0, None);
        let plan = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("idle: {e}"));
        assert_eq!(plan.coins, n32(COINS));
        // P6-X77-f1: a first scan that has not settled refuses too, while
        // the line reads settled (paused, or no sync in this process).
        let flag = |value: &'static str| {
            crate::core::with_runtime(move |rt| {
                crate::send::wallet_db(rt)?
                    .settings_set(crate::send::FIRST_SCAN_PENDING_KEY, value)
                    .unwrap();
                Ok(())
            })
            .unwrap();
        };
        flag("1");
        let e = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .expect_err("the first scan is pending");
        assert_eq!(e, CoreError::StillSyncing);
        flag("0");
        core.plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("cleared: {e}"));
        core.shutdown().await;
    }

    /// No run, no signing hold, no coin held, no pending plan.
    fn nothing_held(what: &str) {
        crate::core::with_runtime(|rt| {
            let slot = &rt.consolidation;
            assert!(slot.plan.is_none(), "{what}: the plan is gone");
            assert!(slot.run.is_none(), "{what}: no run");
            assert!(!slot.in_progress(), "{what}: nothing signs");
            assert!(slot.reserved().is_empty(), "{what}: no coin held");
            Ok(())
        })
        .unwrap();
    }

    /// P6-X44 (closing review): a stored plan whose input names another
    /// transaction of the plan (`InputSource::Output`) is never signed, and
    /// a run in which one transaction spends another's output is never
    /// installed. The confirm's re-check refuses such an input with "the
    /// coins changed"; the signer refuses one on its own line; install
    /// refuses a dependant run. Each time nothing is sent, no run exists
    /// and no coin stays held: a new plan takes every coin again.
    /// Red with the re-check skipping such an input (the signer refuses it
    /// instead), with the signer skipping it (the size check refuses it
    /// instead), and with install's check removed (the run is installed).
    #[tokio::test]
    async fn an_input_off_the_wallet_or_a_dependant_run_is_refused() {
        let _g = crate::core::test_guard(); // P6-G07: this test reaches the runtime slot
        let core = wallet_of_601_coins().await;
        let output = InputSource::Output { round: 0, tx: 0 };
        let mismatch = |e: CoreError, what: &str| {
            assert!(
                matches!(e, CoreError::Other(ref m) if m.starts_with(send::DRAFT_MISMATCH) && m.contains(what)),
                "{what}: {e:?}"
            );
        };

        // 1. The re-check, through the confirm: the second transaction's
        //    first input names round 1's first transaction.
        let plan = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("plan: {e}"));
        crate::core::with_runtime(|rt| {
            let p = rt.consolidation.plan.as_mut().expect("the pending plan");
            p.txs[1].tx.inputs[0].source = output;
            Ok(())
        })
        .unwrap();
        let e = core
            .confirm_consolidation_unlocked(plan.id.expect("a stored plan"))
            .await
            .expect_err("an input that is not a wallet coin must not be signed");
        assert!(
            matches!(e, CoreError::Other(ref m) if m == COINS_CHANGED),
            "the re-check: {e:?}"
        );
        assert!(core.consolidation_status().await.is_none(), "no run");
        nothing_held("the re-check");

        // 2. The signer: a plan that passed the re-check, then the same
        //    input changed before its transaction is signed.
        let plan = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("plan: {e}"));
        let id = plan.id.expect("a stored plan");
        let e = crate::core::with_runtime(|rt| {
            let mut sig = confirm_begin(rt, id)?;
            sig.plan.txs[1].tx.inputs[0].source = output;
            sign_one(rt, &mut sig, 0)?;
            let res = sign_one(rt, &mut sig, 1);
            release_hold(rt, sig.run);
            Ok(res)
        })
        .unwrap()
        .expect_err("the signer refuses an input that is not a wallet coin");
        mismatch(e, "an input that is not a wallet coin");
        nothing_held("the signer");

        // 3. Install: both transactions signed, then the second made to
        //    spend the first one's output.
        let plan = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("plan: {e}"));
        let id = plan.id.expect("a stored plan");
        let e = crate::core::with_runtime(|rt| {
            let mut sig = confirm_begin(rt, id)?;
            sign_one(rt, &mut sig, 0)?;
            sign_one(rt, &mut sig, 1)?;
            let parent = OutPoint {
                txid: sig.signed[0].txid,
                vout: 0,
            };
            sig.signed[1].inputs.push(parent);
            Ok(install(rt, sig))
        })
        .unwrap()
        .expect_err("a run in which one transaction spends another is refused");
        mismatch(e, "a transaction spends another one of the same run");
        assert!(core.consolidation_status().await.is_none(), "no run");
        nothing_held("install");

        // The coins are free: a new plan takes every one of them.
        let plan = core
            .plan_consolidation(THRESHOLD, None, Some(1))
            .await
            .unwrap_or_else(|e| panic!("plan: {e}"));
        assert_eq!(plan.coins, n32(COINS));
        core.shutdown().await;
    }

    /// P6-V33-R: a consolidation transaction's spent values reach the last
    /// check with their coins — a round-1 coin and a later round's parent
    /// output `(txid, 0)`. A pair naming another coin, or the right coin
    /// with another value, is refused; nothing would be sent.
    #[test]
    fn a_wrong_spent_pair_is_refused() {
        use rl_primitives::encoding::{Encodable, Encoder};
        use rl_primitives::hash::Hash256;
        use rl_primitives::tx::TxIn;

        let mut dest_script = vec![0x76, 0xa9, 0x14];
        dest_script.extend([7u8; 20]);
        dest_script.extend([0x88, 0xac]);
        let coin = OutPoint {
            txid: Hash256::of(b"a wallet coin"),
            vout: 3,
        };
        let parent = OutPoint {
            txid: Hash256::of(b"a round-1 transaction"),
            vout: 0,
        };
        let (a, b, fee) = (40_000_000u64, 60_000_000u64, 1_000u64);
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: [coin, parent]
                .into_iter()
                .map(|prev_out| TxIn {
                    prev_out,
                    script_sig: vec![0x30; 107],
                    sequence: 0xFFFF_FFFF,
                })
                .collect(),
            outputs: vec![TxOut {
                value: a + b - fee,
                script: dest_script.clone(),
            }],
            nlocktime: 0,
            extra_payload: vec![],
        };
        let mut e = Encoder::new();
        tx.encode(&mut e).expect("encode");
        let planned = PlannedTx {
            inputs: Vec::new(),
            inputs_sat: a + b,
            size_bytes: e.finish().len(),
            fee_sat: fee,
            output_sat: a + b - fee,
        };
        let shown = reviewed_for(&dest_script, &planned);
        send::check_against_draft(&tx, &[(coin, a), (parent, b)], &shown)
            .expect("the plan's own transaction passes");

        let refused = |spent: &[(OutPoint, u64)], what: &str| {
            let e = send::check_against_draft(&tx, spent, &shown).unwrap_err();
            assert!(
                matches!(e, CoreError::Other(ref m) if m.starts_with(send::DRAFT_MISMATCH) && m.contains(what)),
                "{what}: {e:?}"
            );
        };
        // The parent's other output in place of the destination output.
        let sibling = OutPoint { vout: 1, ..parent };
        refused(
            &[(coin, a), (sibling, b)],
            "input 1 is not the draft's coin",
        );
        // The two pairs in the other order.
        refused(&[(parent, b), (coin, a)], "input 0 is not the draft's coin");
        // The right coins, one value 1 sat off: the fee no longer matches.
        refused(&[(coin, a + 1), (parent, b)], "a miner fee of");
    }
}
